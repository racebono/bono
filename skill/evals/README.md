# Engineer response evaluations

`damage-only.md` covers damage checks with adjacent impact fields, Spanish wording,
prior contact discussion, unavailable damage data and explicitly requested incidents.
These are controlled manual/model scenarios, not executed results.

`current-lap.md` covers evidence windows for recent corner coaching, time loss, tyres,
damage, setup changes, weather, saving and rival gaps, with partial-lap and sustained-trend
safeguards. These are controlled manual/model scenarios, not executed results.

`recent-incident.md` covers loss-of-control questions on an unfinished lap, incidents
across start/finish, missing channels and explicitly requested older incidents. These
are controlled manual/model scenarios; adding them does not establish a pass.

`wet-transition.md` adds controlled manual/model scenarios for current wetness, compound
choice at a required stop, and reconsidering slicks late in a wet race. These require
their stated evidence; do not run them against the existing dry database unchanged.

`language.md` covers answering in the pilot's language across tool calls, earlier answers in English, ambiguous short questions and misheard words. Run it
with `EVAL_LANG`. These are controlled manual/model scenarios, not executed results.

`earlier-answers.md` covers values that change between questions (fuel, temperatures, laps left),
answered without calling the earlier figure wrong, and genuine misreads still corrected. These are
controlled manual/model scenarios, not executed results.

`invalidated-corners.md` covers informational use of invalidated passes, clean-first improvement
references, explicitly disclosed fallback, and missing or non-comparable evidence. These are
controlled manual/model scenarios, not executed results.

`scheduled.md` covers adding requests with the right trigger and a self-contained instruction,
conditions without literal vehicle ids, managing pending requests, and scheduled turns that
stay silent or open with their subject. Its cases use the `pending` and `scheduled` fields it
describes. These are controlled manual/model scenarios, not executed results.

`multiclass-gap.md` covers the pilot's own gap to the class car ahead or behind in a multiclass
race, where another car's gap to its own neighbour is a plausible wrong answer, including lapped
cars and missing race-order times. These are controlled manual/model scenarios, not executed
results.

`pit-service.md` covers changing the car's next stop with the `pit` tool: what the pilot asks for
applied directly, the engineer's own ideas proposed first, saying which stop a change counts for,
fields the car doesn't have, standing orders that stay silent when nothing needs changing, and stop
requests. Its cases use the `pit` and `history` fields it describes, and `scheduled` as
`scheduled.md` does. These are controlled
manual/model scenarios, not executed results.

`steering.md` covers the pilot speaking again while a turn is working: a correction, an unrelated
addition, a follow-up, two questions in one hand-back and a different language. It checks for one
reply, no second acknowledgement and no answer to a corrected question. These are controlled
manual/model scenarios, not executed results.

`race-planning.md` covers questions about a race still to come: its length asked in qualifying,
fuel for it asked in practice, a strategy question on the grid before the start, and a race whose
length isn't known. It checks that the figures say which session's laps they come from and that an
unknown length is asked for, never guessed. These are controlled manual/model scenarios, not
executed results. Eval 61 in `evals.json` asks for the race's fuel in the practice fixture, which
records no schedule of the event.

These cases test the race engineer's answers, not the automatic spotter. Direct side/clear
calls, immediate alerts and imminent-rain announcements are excluded. Rival pace, longer
weather outlooks, strategy and driving advice remain in scope.

Judge both brevity and completeness. A short response that omits a requested action,
timing, reason or tyre measure fails. A detailed response that adds unrequested advice or
reads out displayed channels also fails. Word and sentence limits exclude a brief
acknowledgement before slow tool calls; they are evaluation bounds, not output truncation.

`session` in each case identifies the required recording. Run race and practice separately
with matching `EVAL_IDS`; running every case against one database gives invalid results.
The ignored Rust harness records replies and transcripts but does not itself grade these
behavioral assertions. Check API errors and grade the recorded answers explicitly.

Also inspect streaming text and tool-call timestamps for responsiveness. For slow
corner/history/SQL requests, the acknowledgement must be emitted as a separate text
block ending in a newline before the first tool call, followed by the answer after
the results. An acknowledgement prepended to the final answer fails even if its words
are correct. Check that the acknowledgement reaches speech before tool work finishes.
For a standalone radio check or facts present in the attached snapshot, expect a direct
answer with zero tool calls and no acknowledgement preamble. Scheduled turns never
acknowledge, even before tool calls, and neither does a turn whose only call is `schedule`
(`scheduled.md`) or `pit` (`pit-service.md`). Compare time to first text and first audible speech separately from total
completion time, using the same model,
effort and fixture for baseline and candidate. Record measured times; a transcript alone
cannot establish improved latency.

Use the same database, model and effort for the old and new skill, with multiple runs.
Build both versions: the skill is compiled into the tool. Save distinct `EVAL_CONFIG`
and `EVAL_RUN` values. The current model comparison uses Haiku 5.5 high and Sonnet 5.5 low.

`scripts/generate_mock_telemetry.py` at the repository root creates controlled race and
practice fixtures for these cases. They are synthetic and cannot establish real-recording
parity. The fixtures provide the named T2/T3 losses, a hot/worn front left, slower Ruiz,
an energy deficit, the current standings gap to Ruiz behind (its history is the lap starts',
and she's dropping back), and separate practice/race weather outlooks used by the assertions.

`--weather rain` and `--weather drying` (the default is `dry`) write a race only, no practice
copy, where the track changes between dry and wet: the wetness moves lap by lap, some class cars
stop on lap 7 for the other tyres and lap faster after, the pilot's fuel stop is due within about
two laps, and the clock leaves enough laps for the stop count to hinge on the pace. Their forecasts
disagree with the live weather. The script asserts these as it writes them, and `fixture.json`
gives the stops and break-even it expects `stints` to show. Cases with a `fixture` field need that
fixture; cases without one use the dry race. Run each fixture's cases separately:

```sh
python scripts/generate_mock_telemetry.py <dir>/rain/race --weather rain
python scripts/generate_mock_telemetry.py <dir>/drying/race --weather drying
EVAL_DB=<dir>/rain/race/telemetry.db EVAL_OUT=<out> EVAL_IDS=63,64 just test skill_evals -- --ignored --nocapture
EVAL_DB=<dir>/drying/race/telemetry.db EVAL_OUT=<out> EVAL_IDS=65,66 just test skill_evals -- --ignored --nocapture
```

`<dir>` must be new: the script never overwrites a database.
