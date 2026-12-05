# Engineer v2: proactive calls and speech scheduler (design)

This is the design for engineer v2's **proactive calls and speech scheduler**: deciding when a race
change earns an unasked radio call, defining the call-candidate contract between the Analyst and
the desktop, and timing unsolicited speech (proactive calls and fired pilot-scheduled turns) into
quiet stretches of track without colliding with braking zones, the spotter, or pilot Q&A.

Read [ENGINEER_V2.md](ENGINEER_V2.md) first for why v2 exists, the decisions already made, and how
the systems connect, plus the settled upstream and peer designs:
[ENGINEER_V2_WEATHER.md](ENGINEER_V2_WEATHER.md),
[ENGINEER_V2_STRATEGY.md](ENGINEER_V2_STRATEGY.md),
[ENGINEER_V2_ANALYST.md](ENGINEER_V2_ANALYST.md) (already merged on `engineer-v2` in PR #357), and
`ENGINEER_V2_ANSWER_PATH.md` (Draft PR #359). Once this design is approved and merged onto
`engineer-v2`, it settles the **Call candidate** row in `ENGINEER_V2.md`, clarifies its **Proactive
calls** section, and updates `ENGINEER_V2_ANALYST.md` (and `bono-web#172`) with the settled
proactive-call schema. Like the other `ENGINEER_V2*.md` pages, it is deleted when `engineer-v2`
merges into `master`.

---

## Intent and why

Today's pre-v2 engineer only speaks when the pilot asks a question or when a pilot-created
`schedule` request fires, and every reply plays immediately as soon as synthesis finishes — even in
the middle of a heavy braking zone. It cannot warn the pilot unasked when rain breaks unexpectedly
or when a full-course yellow opens a cheap pit window.

Engineer v2 already computes the underlying signals continuously off the UI thread (all merged on
`engineer-v2` as of `740b777`):
- **Weather model** (`src/engineer/weather/`) publishes live weather state and two surprise scores
  (`forecast` and `plan`) on each weather change.
- **Strategy engine** (`src/engineer/strategy/`) continuously simulates the field and publishes top
  moves with paired leads (`mean ± se`), `held_for` restarts, `follows` stop projections, and
  per-rival `last_actual_stop_prob`.
- **Analyst** (`src/engineer/analyst/`) wakes at race inflection points, keeps `brief_now`, and
  writes the spoken words of proactive calls in the pilot's language.
- **Answer path** (Draft PR #359) handles live pilot Q&A with a `<= 2.85 s` p90 latency budget and
  routes fired pilot-scheduled requests (`mode: "scheduled"`) through `Engineer::speak_scheduled`.

This system bridges those pieces onto the radio so the engineer speaks unasked **only when it
matters**, never repeats the spotter, drops stale calls before they confuse the pilot, and keeps
non-urgent unsolicited chatter out of braking zones.

---

## Goals

- **One source of truth for surprise and stability thresholds:** eliminate mismatched placeholders
  (`0.9` in `feed.rs`, `0.8` in `analyst/worker.rs`, bare `held_for >= 2` in `analyst/gate.rs`) so
  the Strategy Engine, Analyst wake gate, and Proactive Calls agree on what counts as surprising or
  held.
- **Quiet by default, flexible on wrenches:** prevent routine chatter (Lap-1 baselines, noisy
  strategy leads, track-limit counts) while still letting the Analyst speak on unforeseen wrenches,
  `PilotRadio` overrides, `BriefInvalidated` contingencies, or botched stops.
- **Fast on-lap action, stable off-lap shifts:** detect both this-lap box/cancel flips in time to
  beat pit entry (via within-root convergence) and near-term future-stop shifts while staying out
  (via multi-restart stability on `follows`).
- **Machine-checkable call-candidate contract:** replace the Analyst's provisional free-text
  `ProactiveCallCandidate` with typed priority, deadlines, and invalidation tags so Rust can drop
  expired or superseded calls deterministically before playback.
- **Exact spoken-length timing on any circuit:** measure real driven quiet windows from the pilot's
  own lap `Trace` (`Trace::braking_zones()`) and match them against exact pre-synthesized audio
  duration (`samples / sample_rate`), without requiring `lovely-track-data` coverage.
- **Clean audio coexistence:** yield unconditionally to the spotter (urgent and queued non-urgent),
  keep pilot Q&A answers immediate, report true `played` / `dropped` outcomes back to the Analyst,
  and provide the played-call hook for Answer Path's `SpokenTranscript`.
- **Zero blocking on the UI thread** (`AGENTS.md`): all SQLite reads, trace extraction, and TTS
  synthesis run on existing background workers; the UI frame loop only reads tiny snapshots behind
  brief locks.

---

## Non-goals

- **Holding pilot Q&A answers for straights:** Answer Path targets `<= 2.85 s` p90 with live
  streaming and ~0.6 s hard acks; pilot-asked answers stay immediate (yielding only to urgent
  spotter calls as today).
- **Non-analyst proactive calls (templates or local fallback when Analyst is off/429):** per
  `ENGINEER_V2.md`, the Analyst writes the words of proactive calls. When the Analyst is disabled,
  not entitled (`403`), or out of allowance (`429`), proactive calls stay silent (the Spotter and
  pilot-scheduled turns continue normally).
- **Track-limit warnings as proactive calls:** `TrackLimitWarning` (1 point left) stays silent in
  `brief_now` *(decided with the pilot, 2026-12-05)*. If an automatic "last warning" alert is ever
  wanted, it belongs in `Spotter` as a fixed alert rather than an LLM call.
- **Other sims in v1:** LMU first (`ENGINEER_V2.md`), though `TrackWindows` and `SpeechScheduler`
  work over generic `Trace` / `Progress` telemetry so pilot-scheduled turns benefit on every sim
  automatically.
- **Replacing the Spotter:** `Spotter` keeps calling raw facts (traffic, flags, car alerts, weather
  step/rain changes).

---

## Anti-goals

- **Chattering on calm laps or noisy leads:** never speak on Lap-1 baseline wakes, marginal
  within-noise strategy flips, or small timing shifts far from the pit window.
- **Repeating the Spotter:** never announce a raw fact the Spotter already called; add strategic
  meaning only, and let queued spotter calls play first.
- **Leaking unheard calls into chat or transcript:** a call dropped before audio starts must never
  appear in `SpokenTranscript` or pretend to be `played` in `LAST_PROACTIVE_CALL`.
- **New background polling threads or duplicate SQLite connections:** reuse `derived.rs`'s existing
  100 ms tick and `Engineer`'s existing synthesis/playback loop.
- **Blocking the UI thread** (`AGENTS.md`).

---

## Constraints

- **Already on `engineer-v2` (build directly here — decided with the pilot, 2026-12-05):**
  - `src/engineer/tool/derived.rs` ticks every `100 ms` (`TICK` at `derived.rs:33`), builds
    `RaceNow` on `Progress`, calibrates `track.json`, and builds `Trace` (`d`, `t`, `v`, `brake`,
    `throttle`, `pit` at `src/engineer/tool.rs:2527`) with `Trace::braking_zones()`
    (`src/engineer/tool.rs:2727`).
  - `src/engineer/weather/surprise.rs` computes `Surprise { forecast, plan: Option<f64>, label, at,
    change }`, where `Wetter`/`Drier` always have `forecast = 0.0`.
  - `src/engineer/strategy/search.rs` publishes `StrategySnapshot` every `PUBLISH_RACES = 64` races
    (~1.2–2 s in release, `worker.rs:38-44`) with `plans` (`Move`, `lead_over_next`, `held_for`,
    `follows: Option<StopForecast>`) and `rivals` (`last_actual_stop_prob`). `held_for` only
    increments on a `WakeEvent` re-root, and `same_call(StayOut, StayOut)` is always `true`.
  - `src/engineer/analyst/` (`brief.rs`, `gate.rs`, `digest.rs`, `prompt.rs`, `worker.rs`,
    `session.rs`, `client.rs`) is merged in this checkout: `InvalidateTag`, `BriefCheckState`,
    `BriefStore`, `SPOTTER_CALLS`, `LAST_PROACTIVE_CALL` (currently hardcoded `"pending"`), and
    provisional `ProactiveCallCandidate` are all directly editable here.
  - `Synthesizer::synthesize_output` (`src/engineer.rs:829`) synthesizes a single utterance off the
    UI thread into `Speech { samples, sample_rate }` before playback starts. `Engineer::fill_gap`
    (`src/engineer.rs:2196-2213`) already slides a `complete` one-piece `Playback` ahead of a front
    streaming playback whose pilot turn is still thinking (`waiting_on_its_turn()`) after
    `GAP_AFTER = 300 ms`.
  - `Spotter::update` runs *after* `Engineer::update` on each frame (`src/app.rs:372-386`), pauses
    active engineer speech via `engineer.hold(self.saying.is_some())` (`src/spotter.rs:659`), and
    waits for `!engineer.is_speaking()` before starting non-urgent spotter calls
    (`src/spotter.rs:634`).
- **Coordinated server & peer touchpoints:**
  - **`bono-web` (`POST /api/cloud/v1/analyst`, tracked in `racebono/bono-web#172`):** per
    `ENGINEER_V2_ANALYST.md:507-509, 627-633`, `bono-web` enforces the final-turn structured JSON
    schema on the Analyst endpoint (not shipped yet). Updating `ENGINEER_V2.md` and
    `ENGINEER_V2_ANALYST.md` settles the `proactive_call` JSON schema so `bono-web#172` implements
    the final schema directly with no legacy compatibility shims.
  - **Answer Path (Draft PR #359):** not yet merged on `engineer-v2`. Two minimal touchpoints:
    (1) `Engineer` calls a small `on_proactive_played(&text)` hook when a proactive call actually
    starts playing (one line to wire `SpokenTranscript::push_proactive_call(text)` when PR #359
    merges), and (2) routing `Engineer::speak_scheduled` through `SpeechScheduler` covers today's
    scheduled turns immediately and automatically covers PR #359's `mode: "scheduled"` on merge.
- **`AGENTS.md` applies:** simplest design that works, UI thread never blocked, documented library
  behavior only.

---

## Approaches considered

**Dropped up front — Word-count duration estimation:** guessing spoken duration from word count or
characters/second is unnecessary because `Synthesizer::synthesize_output` already synthesizes the
call off-thread into a complete `Speech` buffer before playback, giving exact duration
(`samples.len() / sample_rate`) to the millisecond.

The three viable approaches considered:

1. **Reference-lap quiet windows from `derived.rs` + pure state-machine scheduler inside `Engineer`
   (chosen, 2026-12-05).**
   `derived.rs` extracts quiet stretches between braking zones from the pilot's latest clean lap
   `Trace` using actual driven `(d, t)` times, and publishes a tiny `TrackNow` struct every 100 ms
   behind a short `Mutex`. A pure-Rust `SpeechScheduler` inside `Engineer` pre-synthesizes calls
   off-thread, enforces expiry/invalidation drops, checks `TrackNow` and Spotter/Q&A arbitration on
   each frame, releases ready audio into `Engineer::line`, and reports outcomes back to the Analyst
   and `SpokenTranscript`.
   - *For:* Exact driven time-to-braking-zone (never overestimates available seconds while
     accelerating out of a slow corner); works on **every** track and car class (GT3 vs Hypercar,
     dry vs wet braking points) with or without `track.json`; zero new threads or SQLite
     connections; pure state machine is straightforward to unit-test.
   - *Against:* Needs one completed lap in the weekend before quiet windows are calibrated from
     telemetry (falls back to "not actively braking" on Lap 1 if no Practice/Quali lap exists).
2. **Static `track.json` (`STRAIGHTS` / `TURNS`) + live speed (`distance / speed`).**
   Read calibrated `track.json` straights/turns (`src/track.rs`) and divide remaining straight
   metres by instantaneous speed to check fit.
   - *For:* Works on Lap 1 of a cold race if `lovely-track-data` covers the track and is already
     calibrated.
   - *Against:* Missing on uncovered tracks (and `track.json` itself waits for a completed lap to
     calibrate shift anyway, `derived.rs:4389`); `distance / speed` badly overestimates available
     seconds right out of a slow corner during acceleration, pushing calls into braking zones;
     ignores class-specific and wet braking points.
3. **Dedicated background scheduler thread with its own SQLite reader (like `Spotter`).**
   Run a 20–30 Hz polling thread reading `telemetry.db` directly for position and braking zones.
   - *For:* ~33 ms position latency instead of 100 ms; decoupled from `derived.rs`.
   - *Against:* Duplicates SQLite polling, epoch handling, and braking-zone extraction already built
     in `derived.rs` for negligible gain (100 ms is ~7 m at 250 km/h against a 1.5 s braking buffer),
     and adds cross-thread coordination around `Engineer::line` and `Spotter` holds.

---

## The design

### System overview

```text
derived.rs (100 ms tick)
  ├─ Trace::braking_zones() ──▶ TrackWindows ──▶ TrackNow (short Mutex)
  └─ feed.rs / WeatherNow / StrategySnapshot (shared ProactiveThresholds)
                                       │
                                       ▼
                        Analyst Worker (bg task, Race only)
                          ├─ WakeGate (shared thresholds; InitialBaseline silenced)
                          └─ emits QueuedCall (candidate + wake baseline)
                                       │                       ▲
                                       │ candidate             │ CallOutcome
                                       ▼                       │ (Pending/Played/Dropped)
┌─────────────────────────────────────────────────────────────────────────┐
│ Engineer (UI frame loop — non-blocking, zero I/O)                       │
│   SpeechScheduler (pure state machine)                                  │
│     ├─ inputs: QueuedCall + fired ScheduledAnswer                       │
│     ├─ pre-synthesizes off-thread (Synthesizer::synthesize_output)      │
│     ├─ drops expired / invalidated / superseded / flipped calls         │
│     ├─ checks Spotter::is_busy(), talk/beep, active Q&A, TrackNow       │
│     └─ releases ready Speech onto Engineer::line (fill_gap for Urgent)  │
│           └─ on actual start (Played):                                  │
│                ├─ Analyst CallOutcome::Played (LAST_PROACTIVE_CALL)     │
│                ├─ Engineer::chat entry                                  │
│                └─ played-call hook (SpokenTranscript when PR #359 lands)│
└─────────────────────────────────────────────────────────────────────────┘
```

---

### 1. When a change earns a call (three-part gating split & shared thresholds)

*(Split decided with the pilot, 2026-12-05.)*

1. **Upstream in Rust (shared thresholds & wake gating):**
   One `ProactiveThresholds` struct (in `src/engineer/proactive.rs`) is used by both
   `derived/feed.rs` (for `WakeEvent::WeatherSurprise`) and `analyst/gate.rs` + `analyst/worker.rs`
   (for `WeatherSurprise`, `RivalSurpriseStop`, and `StrategyFlipHeld`), replacing today's
   mismatched `0.9` / `0.8` placeholders and bare `held_for >= 2`:

   | Signal | Rule (starting defaults; tunable in evaluation) |
   |---|---|
   | **Weather surprise** | `surprise.forecast >= 0.75` **and** `surprise.plan >= 0.85`. Both must hold (`plan == None` never triggers). Because `Wetter`/`Drier` have `forecast = 0.0` (`ENGINEER_V2_WEATHER.md`), wetness rate alone never triggers a weather call; it speaks only if it moves the strategy. |
   | **Rival stop surprise** | `last_actual_stop_prob < 0.15`. Wakes the Analyst; never a proactive call by itself unless it changes our plan (`ENGINEER_V2.md`). |
   | **Strategy flip — Track 1: This-lap `Move` flip & cancellations** *(Two-speed flip detection, decided with the pilot 2026-12-05)* | The Strategy Engine's #1 depth-1 `Move` (`call_text`, ignoring fuel-only shrink) differs from the last committed move (`StayOut ↔ BoxNow/BoxOpposite/Mirror`, or compound/tyres/repair change on `BoxNow`), **and** both hold: **(1) Within-root convergence (or multi-root hold):** either `held_for >= 2`, **or** (`races_simulated >= 256` and this move stayed #1 across `>= 2` consecutive published snapshots from the current root — ~5–8 s, fast enough to beat pit entry on a quiet lap or cancel a previously-called this-lap box back to `StayOut`). **(2) Clear paired lead over distinct call *(Builder-check call)*:** `lead_over_distinct_call` is `None` (only one legal move exists, e.g. forced stop) **or** `(pos_mean > 2.0 * pos_se && pos_mean >= 0.15)` **or** `(time_s_mean > 2.0 * time_s_se && time_s_mean >= 2.0)`. |
   | **Strategy flip — Track 2: Near-term `follows` shift while `StayOut` leads** *(Two-speed flip detection, decided with the pilot 2026-12-05)* | `#1` remains `Move::StayOut`, and `plans[0].follows` has `share >= 0.6` and `lap_median <= current_lap + 5`, and differs materially from the last committed projected stop (compound changed, **or** `|lap_median - committed_lap| >= 2` laps). Fires `StrategyFlipHeld` once that shifted stop holds across **`>= 2` consecutive Strategy Engine re-roots** *(my call)*. |

   - **Small Strategy Engine addition *(Builder-check call)*:** `plans[0].lead_over_next` in
     `src/engineer/strategy/search.rs:616` compares `order[0]` strictly against `order[1]` across
     all ~20–43 move variants, which suppresses clear `StayOut -> BoxNow` flips when two `BoxNow`
     fuel variants are 0.1 s apart and can be negative when a conditional move is demoted below
     `StayOut` (`search.rs:99-101`). Add one field `lead_over_distinct_call: Option<LeadDelta>` on
     `PlanSummary` (populated for rank 1 in `SearchSession::snapshot`, ~8 lines): the paired lead
     of `order[0]` over the highest-ranked **unconditional** move with `!same_call(order[0], m)`
     (skipping fuel-only siblings and demoted conditionals; `None` when only one legal call exists).
   - **`InitialBaseline` is hard-silenced for proactive calls:** on a wake whose only reason is
     `InitialBaseline`, the digest marks `PROACTIVE_CALL_ALLOWED: no` and the worker drops any
     `proactive_call` returned on that wake (updating `brief_now` only).
   - **All other Analyst wakes** (`FcyChange`, `PhaseChange`, `Damage`, `FlatOrDetached`,
     `Overheating`, `Penalty`, `PilotRadio`, `WeatherSurprise`, `RivalSurpriseStop`,
     `StrategyFlipHeld`, `PitWindowEntered`, `ApproachingStop`, `OurPitStopFinished`,
     `BriefInvalidated`) wake normally so unforeseen wrenches, `PilotRadio` overrides,
     `BriefInvalidated` contingencies, and botched stops are never censored by a fixed allowlist.

2. **In the Analyst (judgment & wording once woken):**
   The Analyst prompt (`src/engineer/analyst/prompt.rs`) states the proactive-call rules explicitly:
   - Return `proactive_call: null` unless one of the following holds:
     1. a sudden or unaccounted-for race change needs strategic action or awareness (FCY cheap
        window, unexpected rain, damage/flat/overheating pit decision, penalty/wrench, botched stop);
     2. the preferred strategy changed and calls for action soon (including a this-lap box/cancel,
        a near-term `follows` shift, an override after a `PilotRadio` remark, or a
        `BriefInvalidated` contingency);
     3. **`ApproachingStop`:** once per stint (~2–3 laps before the projected stop), give a brief
        pit-wall heads-up with target lap and service *(decided with the pilot, 2026-12-05)*.
   - **Stay silent** (`null`) on:
     - **`TrackLimitWarning`** (1 point left) — record it in `brief_now` only *(decided with the
       pilot, 2026-12-05)*;
     - `PROACTIVE_CALL_ALLOWED: no` (`InitialBaseline`);
     - routine status confirmations (e.g. normal stop completed with no issue, plan unchanged);
     - rival stop estimates that do not change our plan;
     - anything already announced in `SPOTTER_CALLS` or `LAST_PROACTIVE_CALL` (add what it means
       for *us*, never repeat the spotter's raw fact).

3. **Downstream in Rust (scheduler hygiene drops):**
   Every candidate is validated, timed, and checked against deadlines, `invalidate_when` tags,
   superseding wakes, and `strategy_move_id` flips right up until playback starts.

---

### 2. Call-candidate contract (connection owned here)

Replaces the provisional `ProactiveCallCandidate` in `ENGINEER_V2_ANALYST.md`,
`src/engineer/analyst/brief.rs`, and `bono-web`'s `POST /api/cloud/v1/analyst` final-turn JSON
schema (`racebono/bono-web#172`).

#### Wire / Analyst output schema (`proactive_call` field, nullable)

```json
{
  "text": "Full course yellow, cheap stop window is open. Box this lap for mediums and fuel to the flag.",
  "lang": "en",
  "priority": "urgent",
  "deadline": "pit_entry_this_lap",
  "invalidate_when": ["fcy_ends", "our_pit_stop"]
}
```

#### Rust types (`src/engineer/proactive.rs`)

`InvalidateTag` and `BriefCheckState` remain canonical in `src/engineer/analyst/brief.rs` (already
merged on `engineer-v2`) and are imported directly by `src/engineer/proactive.rs` and
`src/engineer/scheduler.rs`, guaranteeing 1:1 lap and pit-stop semantics with `RaceNow`.

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallPriority {
    /// Must act this lap (FCY box, flat/damage box, box opposite, stay-out cancellation): plays
    /// immediately anywhere on track, yielding only to the spotter and pilot talking/beeping.
    Urgent,
    /// Important update with time to wait (approaching stop, unexpected rain, near-term strategy
    /// shift): waits for a quiet straight long enough for its exact spoken length.
    Normal,
}

/// Machine-checkable expiry serialized as a single tag string:
/// `"pit_entry_this_lap"`, `"end_of_lap"`, `"after_laps:<N>"`, `"after_seconds:<N>"`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CallDeadline {
    PitEntryThisLap,
    EndOfLap,
    /// Expires once `lap >= baseline.lap + N` (N >= 1)
    AfterLaps(u32),
    /// Expires once `session_time_s >= baseline_s + N` (clamped to 5..=180 s)
    AfterSeconds(f64),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProactiveCallCandidate {
    /// Single-line plain spoken TTS in the pilot's language (no markdown, symbols, or line breaks;
    /// max 40 words so calls stay terse and fit on straights).
    pub text: String,
    /// Two-letter language code matching `pilot_lang` in the digest.
    pub lang: String,
    pub priority: CallPriority,
    pub deadline: CallDeadline,
    /// Reuses `analyst::brief::InvalidateTag` (`fcy_ends`, `fcy_starts`, `our_pit_stop`,
    /// `wetness_step_change`, `rain_level_change`, `after_laps:<N>`).
    #[serde(default)]
    pub invalidate_when: Vec<InvalidateTag>,
}
```

- **Validation rules:** non-empty `text`, no control characters or markdown/symbol characters
  (`*`, `#`, `` ` ``, `/`), word count `<= 40` *(my call)*, valid `priority` and `deadline`. A bad
  proactive call is logged and dropped on its own without blocking publication of `brief_now`
  (preserving `analyst/brief.rs`'s existing behavior).

#### Desktop envelope & deterministic drop rules (`QueuedCall`)

When the Analyst worker hands a validated `ProactiveCallCandidate` to `Engineer`, it wraps it in a
desktop-owned `QueuedCall` carrying metadata captured when the wake's **digest was built** (never
when the HTTP response returned, so events that happened mid-wake still drop the call):

- `id: u64` — monotonic per session, used to match `CallOutcome` reports.
- `candidate: ProactiveCallCandidate`
- `baseline: BriefCheckState` (`lap`, `under_fcy`, `pit_stops`, `wetness_step`, `rain_level` —
  from `RaceNow` + `WeatherNow`)
- `baseline_session_time_s: f64`
- `strategy_move_id: Option<String>` — populated **only** when the wake had
  `brief.posture == Posture::TrustEngine` and included `StrategyFlipHeld` on a depth-1 `Move` flip
  *(my call: never set on `OverrideEngine` calls like FCY boxes, where the green-flag Strategy
  Engine intentionally still ranks `StayOut` #1)*.
- `epoch: i64` — current recording epoch.

A queued (not yet started) proactive call is **dropped** immediately if any of these occur:
1. **Deadline passed:**
   - `PitEntryThisLap`: `now.lap > baseline.lap`, or `now.in_pit_lane`, or
     `(now.lap == baseline.lap && now.lap_distance_m >= pit_entry_m)`.
   - `EndOfLap`: `now.lap > baseline.lap`.
   - `AfterLaps(n)`: `now.lap >= baseline.lap + n`.
   - `AfterSeconds(s)`: `now.session_time_s >= baseline_session_time_s + s`.
   - **Hard age cap (all calls):** `now.session_time_s >= baseline_session_time_s + 180.0` *(my
     call)*, or wall-clock age exceeds 180 s if paused/stalled.
2. **Invalidation tag fired:** any tag in `candidate.invalidate_when` fires between `baseline` and
   current `BriefCheckState` (using `InvalidateTag::fired` in `brief.rs`).
3. **Strategy flipped back:** `strategy_move_id` is `Some(id)` and the Strategy Engine's current #1
   `call_text` no longer equals `id`.
4. **Superseded by a newer wake:** a new Analyst wake publishes a newer `ProactiveCallCandidate`
   (replaces any unplayed queued proactive call), or publishes a new `BriefSnapshot` whose `call`
   changed with `proactive_call: None` (drops any unplayed older proactive call whose brief it
   replaced).
5. **Session / epoch boundary:** recording epoch crosses `session`, `clock_rollback`, or `replay`,
   or race phase becomes `over`.
6. **No voice / synthesis error / no speaker:** cannot be spoken aloud.

#### Outcome feedback loop

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallStatus {
    Pending,
    Played,
    Dropped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallOutcome {
    pub id: u64,
    pub status: CallStatus,
}
```

- When the Analyst worker emits a call, it records `last_call` with `status: "pending"` and `id`.
- When `SpeechScheduler` starts audio output for that call (`started == true`), it sends
  `CallOutcome { id, status: Played }` to the Analyst worker (updating `LAST_PROACTIVE_CALL` to
  `"played"`), appends `candidate.text` to `Engineer::chat`, and invokes the played-call hook (wired
  to `SpokenTranscript::push_proactive_call(candidate.text)` once Answer Path PR #359 merges).
- When `SpeechScheduler` drops the call before it plays (for any reason above), it sends
  `CallOutcome { id, status: Dropped }` to the Analyst worker (updating `LAST_PROACTIVE_CALL` to
  `"dropped"`), and writes **nothing** to the played-call hook or `Engineer::chat`.

---

### 3. Track quiet windows (`TrackWindows` & `TrackNow` in `derived.rs`)

Built and refreshed inside the derived thread (`src/engineer/tool/derived.rs`), off the UI thread.

#### Extracting `TrackWindows` from a clean lap `Trace`

Whenever the player completes a clean lap (non-pit, non-invalid, green — or an invalidated non-pit
lap as a fallback if no clean lap exists yet, mirroring `derived.rs`'s `find_braking_zones`
fallback; carrying over from Practice/Qualifying earlier in the same weekend on the same track and
car so Race Lap 1 already has windows when the pilot ran practice):

1. Build `Trace` (`d`, `t`, `brake`, `throttle`, `length` at `src/engineer/tool.rs:2527`) and call
   `trace.braking_zones()` (`src/engineer/tool.rs:2727`) to get sorted `(brake_start_m, apex_m)`
   pairs.
2. For each braking zone `(brake_start_m, apex_m)`:
   - Find `exit_m`: the first sample after `apex_m` (wrapping across the line if needed) where
     `throttle >= THROTTLE_ON` (`0.90`) or where braking is off and speed stops falling, capped at
     the next zone's `brake_start_m` *(my call: avoids starting a call right at the apex while the
     pilot is still balancing the car mid-corner)*.
   - The interval `[brake_start_m, exit_m]` is a **busy zone**. Overlapping or very tight gaps
     between consecutive busy zones (e.g. chicanes with `< 1.5 s` between exit and the next brake)
     merge into one busy zone.
3. The gaps between consecutive busy zones (wrapping `length -> 0` across start/finish) are the
   **quiet stretches**. For each stretch, keep the trace's `(d, t)` samples (subsampled to ~25–50 m
   so lookup is tiny) and precompute:
   - `usable_end_t = next_brake_start_t - BRAKE_BUFFER_S`, where `BRAKE_BUFFER_S = 1.5 s` *(my
     call: clears the pilot's headspace before the 150 m braking board)*.
   - `max_quiet_window_s`: the longest stretch's total usable duration on the lap, plus its entry
     distance `longest_start_m`.
4. **Refresh on condition shifts:** whenever the player finishes a newer clean lap (including after
   wetness changes between dry and wet), rebuild `TrackWindows` from the latest clean lap so wet
   braking points and slower straight speeds update automatically.
5. **`pit_entry_m` resolution (for `PitEntryThisLap`):**
   - Prefer calibrated `track.json`'s `pitentry * length` (`derived.rs:7856`) when present;
   - Else if the player already pitted on this track this weekend, use the lap distance where
     `in_pit_lane` first turned true;
   - Else fall back to `0.90 * length` *(my call: conservative end-of-lap cutoff when no track
     description exists)*.

#### Publishing `TrackNow` on the 100 ms tick

On every `derived.rs` 100 ms tick, read the player's latest telemetry row (using the same `lap`,
`under_fcy`, `pit_stops`, `wetness_step`, `rain_level` definitions as `RaceNow` / `BriefCheckState`)
and write one tiny `TrackNow` struct behind a short `Mutex<Option<TrackNow>>`:

```rust
#[derive(Clone, Debug, PartialEq)]
pub struct TrackNow {
    pub epoch: i64,
    pub session_time_s: f64,
    pub lap: u32,
    pub lap_distance_m: f64,
    pub track_length_m: f64,
    pub braking: bool,
    pub in_pit_lane: bool,
    pub under_fcy: bool,
    pub pit_stops: u32,
    pub wetness_step: u8,
    pub rain_level: u8,
    /// True once `TrackWindows` has been built from a completed lap on this track
    pub has_windows: bool,
    /// Driven seconds from current `lap_distance_m` to `(next_brake_start - BRAKE_BUFFER_S)`,
    /// or `None` when inside a busy zone, past the buffer, or `!has_windows`.
    pub time_to_next_brake_s: Option<f64>,
    /// Longest usable quiet stretch on the lap (s), 0.0 when `!has_windows`
    pub max_quiet_window_s: f64,
    /// True when the car is in the opening portion of the lap's longest quiet stretch
    /// (for calls longer than `max_quiet_window_s`)
    pub at_longest_window_entry: bool,
    /// Lap distance (m) of pit entry for `PitEntryThisLap`
    pub pit_entry_m: Option<f64>,
}
```

At 100 ms tick rate, position resolution is ~7 m at 250 km/h — well inside the 1.5 s (~100 m)
braking buffer, with zero extra threads or SQLite connections.

---

### 4. `SpeechScheduler` & audio arbitration (inside `Engineer`)

`SpeechScheduler` is a pure-Rust state machine owned by `Engineer` and stepped every frame inside
`Engineer::update` / `Engineer::play` (zero I/O, zero blocking).

#### Inputs it schedules
1. **Proactive calls** (`QueuedCall` from the Analyst worker channel):
   - Single active pending slot for proactive calls: a newer `QueuedCall` replaces any unplayed
     proactive call (marking the older one `CallStatus::Dropped`), so contradictory calls never
     queue up behind each other.
   - Immediately starts off-thread synthesis via `Synthesizer::synthesize_output` (`src/engineer.rs:829`)
     as soon as it arrives, resolving `lang` via `Engineer::voice`. When synthesis completes, it
     holds the ready `Speech` and exact `duration_s = speech.samples.len() as f64 / speech.sample_rate as f64`.
2. **Fired pilot-scheduled turns** (`ScheduledAnswer` from `Schedule` / `Engineer::speak_scheduled`):
   - Pre-synthesized in one piece exactly as `speak_scheduled` does today (`src/engineer.rs:801`),
     then held in `SpeechScheduler` at `CallPriority::Normal` instead of joining `Engineer::line`
     immediately.
   - Keeps its existing `Schedule::is_stale`, `Schedule::resolved`, `unheard` note, and chat-detail
     behavior when dropped stale before a straight opens.

#### Release & arbitration rules (checked every frame)

1. **Always expire/drop first:** evaluate every waiting item against `TrackNow`, `BriefCheckState`,
   strategy #1 `call_text` (for `TrustEngine` depth-1 flip calls), and `Schedule::is_stale`. Report
   any drops immediately.
2. **Spotter always goes first:**
   - Because parked calls stay inside `SpeechScheduler` (not `Engineer::line`), `engineer.is_speaking()`
     returns `false` while they wait — parked calls **never** block non-urgent spotter calls.
   - Add a tiny `Spotter::is_busy(&self) -> bool` (`self.saying.is_some() || !self.queue.is_empty()`)
     passed into `Engineer::update` (solving the `src/app.rs:372-386` frame-order race where
     `engineer.update` runs before `spotter.update`). `SpeechScheduler` releases **nothing** while
     `spotter_busy || self.held()` (spotter playing, spotter queued, pilot talking, or talk beep).
3. **Coexistence with Pilot Q&A:**
   - Pilot Q&A turns stream straight onto `Engineer::line` immediately as today — they do **not**
     pass through `SpeechScheduler`.
   - **`Normal` proactive calls and scheduled turns** wait until `self.turn.is_none()` and both
     `self.incoming` and `self.line` are empty (and proactive calls are **not** dropped merely
     because the pilot asked a routine question like *"Gap behind?"* — they wait and re-check
     expiry/invalidation afterward).
   - **`Urgent` proactive calls** *(Builder-check call)*:
     - Never cut off an actively playing Q&A sentence.
     - If `self.line` is empty (or if `self.line[0].waiting_on_its_turn()` is true because a Hard
       pilot turn is silently running SQL after its short ack drained), release the `Urgent` call
       onto `Engineer::line` as a `complete = true` `Playback`: `Engineer::fill_gap()`
       (`src/engineer.rs:2196-2213`) already slides a `complete` playback cleanly ahead of a
       `waiting_on_its_turn()` front playback after `GAP_AFTER = 300 ms` without interrupting
       active audio.
4. **Track-window check (once audio arbitration is clear and synthesis is ready):**
   - **`Urgent` proactive call:** release onto `Engineer::line` **immediately anywhere on track**
     *(decided with the pilot, 2026-12-05)*.
   - **`Normal` proactive call (ahead of scheduled turns), then pilot-scheduled turn:** release onto
     `Engineer::line` if **any** of these holds:
     - `track.under_fcy || track.in_pit_lane` *(free-to-play: no racing braking zones)*;
     - `!track.has_windows && !track.braking` *(Lap-1 fallback before any lap trace exists)*;
     - `track.time_to_next_brake_s.is_some_and(|t| t >= duration_s)` *(fits cleanly before next
       braking zone with buffer)*;
     - `track.has_windows && duration_s > track.max_quiet_window_s && track.at_longest_window_entry`
       *(fallback for a call longer than every quiet stretch on a tight circuit)*.
5. **Mid-playback spotter interruption:**
   - If an urgent spotter call interrupts a playing proactive/scheduled call via `engineer.hold(true)`,
     `SentenceQueue` pauses as today (`RESUME_BEHIND = 0.4 s`).
   - When the spotter finishes, before resuming, re-check expiry/invalidation/superseding for that
     active proactive call: if it is now stale (e.g. FCY ended or car passed pit entry while
     `"car left"` played), drop the remainder cleanly rather than speaking outdated words; otherwise
     resume normally *(my call)*.

---

### 5. Module layout & threading *(my call)*

All work builds directly on `engineer-v2` (`740b777`, with Strategy Engine + Analyst already merged):

- **`src/engineer/proactive.rs`** — pure types and rules (no I/O, unit-testable):
  - `ProactiveThresholds` (shared weather surprise, rival stop surprise, and two-speed strategy
    flip rules);
  - `StrategyFlipTracker` / `strategy_flip_earns_wake(...)` (Track 1 within-root convergence +
    `lead_over_distinct_call`, Track 2 `follows` multi-restart stability);
  - `CallPriority`, `CallDeadline`, `ProactiveCallCandidate` (with serde + validation),
    `QueuedCall`, `CallStatus`, `CallOutcome`.
- **`src/engineer/scheduler.rs`** — pure track-window & speech-scheduler state machine (no I/O, no
  SDL, unit-testable with synthetic traces and fake clocks):
  - `TrackWindows` (extracted from `Trace`), `TrackNow`;
  - `SpeechScheduler` (`enqueue_proactive`, `enqueue_scheduled`, `on_brief_published`,
    `on_epoch_boundary`, `step(...) -> SchedulerActions`).
- **`src/engineer/strategy/search.rs`:**
  - Add `lead_over_distinct_call: Option<LeadDelta>` to `PlanSummary` for rank 1 (~8 lines).
- **`src/engineer/tool/derived.rs` & `feed.rs`:**
  - `derived.rs`: compute `TrackWindows` when a clean/fallback player lap finishes (carrying across
    same-weekend sessions on the same track/car), publish `TrackNow` every 100 ms behind a short
    `Mutex`, expose `EngineerTool::track_now()`.
  - `feed.rs`: replace hardcoded `SURPRISE_SCORE = 0.9` with `ProactiveThresholds::default()`.
- **`src/engineer/analyst/` (`brief.rs`, `gate.rs`, `worker.rs`, `session.rs`, `prompt.rs`,
  `digest.rs`):**
  - Replace provisional `ProactiveCallCandidate` with `proactive::ProactiveCallCandidate` and wrap
    emitted calls in `QueuedCall`;
  - Align `gate.rs` and `worker.rs` to `ProactiveThresholds` + `StrategyFlipTracker`, silence
    `InitialBaseline`, consume `CallOutcome` to update `LAST_PROACTIVE_CALL`, and update `prompt.rs`
    rules (`ApproachingStop` allowed, `TrackLimitWarning` silent).
- **`src/engineer.rs`, `src/spotter.rs`, `src/app.rs`:**
  - `Spotter::is_busy(&self) -> bool` passed into `Engineer::update`;
  - `Engineer` owns `SpeechScheduler`, pre-synthesizes proactive & scheduled items off-thread,
    releases them onto `Engineer::line` (using `fill_gap` for `Urgent` during thinking gaps),
    appends `Played` proactive calls to `Engineer::chat`, sends `CallOutcome` back to Analyst, and
    calls the played-call hook (wired to `SpokenTranscript::push_proactive_call` when Answer Path
    PR #359 merges).
- **`bono-web` (tracked in `racebono/bono-web#172`):**
  - Enforce the settled `proactive_call` JSON schema (`text`, `lang`, `priority`, `deadline`,
    `invalidate_when`) on `POST /api/cloud/v1/analyst` final turns.

---

### 6. Changes needed in `ENGINEER_V2.md` once approved

1. **Connections table — `A call candidate` row:** mark **Settled**, pointing to
   `ENGINEER_V2_PROACTIVE.md`:
   - `ProactiveCallCandidate`: `text` (single-line plain TTS, `<= 40` words), `lang`,
     `priority` (`urgent` | `normal`), `deadline` (`pit_entry_this_lap` | `end_of_lap` |
     `after_laps:<N>` | `after_seconds:<N>`), `invalidate_when` (reusing `InvalidateTag`).
   - Desktop wraps with `baseline` (`BriefCheckState` + time), `epoch`, and optional
     `strategy_move_id` (`TrustEngine` depth-1 flips only), reports `CallOutcome` (`pending` |
     `played` | `dropped`) back to the Analyst, and pushes only `played` calls to Answer Path's
     `SpokenTranscript`.
   - Shared `ProactiveThresholds` read by `feed.rs` and `analyst/gate.rs`.
2. **Connections table — Strategy engine row:** note `lead_over_distinct_call` on the leading move
   in `StrategySnapshot`.
3. **Proactive calls (decided) section:** note the settled edge cases (`ApproachingStop` allows a
   short once-per-stint heads-up; `TrackLimitWarning` stays silent in `brief_now`; `Urgent` calls
   play immediately anywhere on track while `Normal` calls and pilot-scheduled turns wait for
   reference-lap quiet windows; two-speed stability for this-lap moves vs `follows` shifts).
4. **System #5 (Proactive calls and speech scheduler):** point to `ENGINEER_V2_PROACTIVE.md`.

---

## Left to the builder

- **Exact constant tuning (verified during evaluation):** `ProactiveThresholds` defaults (`0.75` /
  `0.85` weather surprise, `0.15` rival stop prob, Track-1 `256` races / `2` snapshots, paired lead
  `2σ` + `0.15` pos / `2.0 s`, Track-2 `follows` `>= 0.6` share / `<= 5` laps / `>= 2` lap shift /
  `>= 2` re-roots), `BRAKE_BUFFER_S` (`1.5 s`), `MAX_CALL_AGE_S` (`180 s`), `MAX_PROACTIVE_WORDS`
  (`40`), and the `at_longest_window_entry` tolerance window (e.g. first 1.5 s or 100 m of the
  longest stretch).
- **Exact `exit_m` heuristic on `Trace`** (handling partial-throttle wet corners or coasting
  corners cleanly without merging the entire lap into one busy zone).
- **Exact `Engineer::chat` presentation / i18n detail string** for played proactive calls.
- **Tests:**
  - `proactive.rs` unit tests: weather surprise dual-score gating (including `plan == None` and
    wetness `forecast == 0.0`), rival stop threshold, Track-1 within-root convergence +
    `lead_over_distinct_call` (including multi-variant `BoxNow`, demoted conditional, `None` forced
    stop, and `BoxNow -> StayOut` cancellation), Track-2 `follows` multi-restart shift detection,
    `CallDeadline` serde round-trip and validation (rejecting empty text, markdown, control chars,
    >40 words).
  - `scheduler.rs` unit tests: `TrackWindows` extraction from synthetic traces (including
    start/finish wrap-around, chicane merging, wet braking-point shift); exact spoken-length fit vs
    wait vs drop on expiry; `Urgent` immediate anywhere; `Normal` free-to-play under FCY, pit lane,
    and Lap-1 fallback; call-longer-than-longest-straight fallback; `TrustEngine` `move_id` flip
    drop vs `OverrideEngine` FCY preservation; `InvalidateTag` and `PitEntryThisLap` drops;
    superseding by newer wake.
  - `engineer.rs` integration tests: `Spotter::is_busy()` preempting queued proactive/scheduled
    calls (including on the frame a Q&A finishes); parked proactive calls not blocking non-urgent
    spotter calls; `Urgent` sliding into a thinking pilot turn's gap via `fill_gap`; `Played` vs
    `Dropped` feedback to Analyst and played-call hook (verifying dropped calls never fire the hook
    or enter chat); mid-playback spotter pause dropping an expired proactive call instead of
    resuming stale audio.
