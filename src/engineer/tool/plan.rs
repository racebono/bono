//! Hard's `score_custom_plan` (`answer::prompt::score_custom_plan_tool_def`): the tool's input read
//! into the strategy engine's `CustomPlan`, scored against its current race search, and answered
//! in words. The input is the analyst's `score_custom_plan`'s (`analyst::plan`), its `service` read
//! the same way, but for naming the rival by vehicle id, as Hard's snapshot does.

use super::{
    Engineer,
    derived::custom_plan_text,
    orders::{FuelPhaseArg, PhaseScope, parse_fuel_phases},
};
use crate::{
    engineer::strategy::{
        Move,
        orders::StintFuelTarget,
        plan::{ServiceArgs, parse_service},
        search::CustomPlan,
    },
    provider::ToolHandler,
};
use anyhow::anyhow;
use serde::Deserialize;
use serde_json::Value;

/// `score_custom_plan`, run on the engineer tool's strategy engine
#[derive(Clone)]
pub struct ScorePlanTool {
    tool: Engineer,
}

impl ScorePlanTool {
    pub const NAME: &'static str = "score_custom_plan";

    pub fn new(tool: Engineer) -> Self {
        Self { tool }
    }

    /// The plan scored, or why it couldn't be: the input isn't a plan, or there's no race search
    /// to score it on (outside races, before the search's first results, or no answer in time)
    async fn run(&self, input: Value) -> anyhow::Result<String> {
        let plan = parse(&input).map_err(|e| anyhow!("not a plan: {e}"))?;
        let result = (self.tool.score_custom_plan(plan).await).ok_or_else(|| {
            anyhow!(
                "the strategy engine didn't score it: no race search yet (only in races, once \
                 STRATEGY_NOW is in the snapshot), or no answer in time"
                )
            })?
            .map_err(|rule| anyhow!("our tyres left can't cover this stop: {rule}"))?;
        Ok(custom_plan_text(&result))
    }
}

impl ToolHandler for ScorePlanTool {
    type Input = Value;

    /// Waits for the strategy engine's answer without holding a thread (see
    /// [`Engineer::score_custom_plan`])
    fn handle(
        &self,
        input: Value,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
        let tool = self.clone();
        async move { tool.run(input).await }
    }
}

/// `score_custom_plan`'s input, as the model sends it
#[derive(Deserialize)]
struct PlanArgs {
    plan: PlanKind,
    lap: Option<u32>,
    target_vehicle_id: Option<i64>,
    service: Option<ServiceArgs>,
    save_pct: Option<f64>,
    target_burn: Option<f64>,
    phases: Option<Vec<FuelPhaseArg>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlanKind {
    StayOut,
    BoxNow,
    BoxOpposite,
    Mirror,
    StopOnLap,
}

/// The plan in `input`, or why it isn't one. The tool's schema can't say which fields a plan
/// needs, so they're checked here
fn parse(input: &Value) -> Result<CustomPlan, String> {
    let args: PlanArgs = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
    let target = || {
        args.target_vehicle_id
            .ok_or("box_opposite and mirror need target_vehicle_id")
    };
    let base = match args.plan {
        PlanKind::StayOut => CustomPlan::Move(Move::StayOut),
        PlanKind::BoxNow => CustomPlan::Move(Move::BoxNow(parse_service(args.service)?)),
        PlanKind::BoxOpposite => CustomPlan::Move(Move::BoxOpposite {
            target_vehicle_id: target()?,
            service: parse_service(args.service)?,
        }),
        PlanKind::Mirror => CustomPlan::Move(Move::Mirror {
            target_vehicle_id: target()?,
            service: parse_service(args.service)?,
        }),
        PlanKind::StopOnLap => CustomPlan::StopOnLap {
            lap: args
                .lap
                .filter(|&lap| lap >= 1)
                .ok_or("stop_on_lap needs lap, 1 or more")?,
            service: parse_service(args.service)?,
        },
    };
    match (args.save_pct, args.target_burn, args.phases) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) | (_, Some(_), Some(_)) => {
            Err("give at most one of save_pct, target_burn, or phases".into())
        }
        (Some(pct), None, None) => {
            if !pct.is_finite() || !(0.0..100.0).contains(&pct) {
                return Err("save_pct must be between 0 and 100".into());
            }
            Ok(CustomPlan::WithFuelTarget {
                plan: Box::new(base),
                schedule: StintFuelTarget::SavePct(pct).into(),
            })
        }
        (None, Some(burn), None) => {
            if !burn.is_finite() || burn <= 0.0 {
                return Err("target_burn must be > 0".into());
            }
            Ok(CustomPlan::WithFuelTarget {
                plan: Box::new(base),
                schedule: StintFuelTarget::TargetBurn(burn).into(),
            })
        }
        (None, None, Some(phases)) => {
            let schedule = parse_fuel_phases(phases, PhaseScope::WhatIf)
                .map_err(|e| e.to_string())?;
            Ok(CustomPlan::WithFuelTarget {
                plan: Box::new(base),
                schedule,
            })
        }
        (None, None, None) => Ok(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::strategy::{Compound, FuelTarget, PitServiceChoice};
    use serde_json::json;

    fn medium() -> PitServiceChoice {
        PitServiceChoice::new_set(Compound::from_name("Medium"), FuelTarget::ToFlag)
    }

    #[test]
    fn score_custom_plan_input_needs_its_conditional_fields() {
        let service = json!({
            "compound": "Medium",
            "change_tyres": true,
            "fuel": "to_flag",
            "repair_bodywork": false
        });
        assert_eq!(
            parse(&json!({"plan": "stay_out"})),
            Ok(CustomPlan::Move(Move::StayOut))
        );
        assert_eq!(
            parse(&json!({"plan": "stay_out", "save_pct": 4.0})),
            Ok(CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: StintFuelTarget::SavePct(4.0).into(),
            })
        );
        assert_eq!(
            parse(&json!({"plan": "stay_out", "target_burn": 3.3})),
            Ok(CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: StintFuelTarget::TargetBurn(3.3).into(),
            })
        );
        assert!(
            parse(&json!({"plan": "stay_out", "save_pct": 4.0, "target_burn": 3.3})).is_err()
        );
        assert_eq!(
            parse(&json!({"plan": "box_now", "service": service})),
            Ok(CustomPlan::Move(Move::BoxNow(medium())))
        );
        assert_eq!(
            parse(&json!({"plan": "stop_on_lap", "lap": 30, "service": service})),
            Ok(CustomPlan::StopOnLap {
                lap: 30,
                service: medium()
            })
        );
        assert_eq!(
            parse(&json!({"plan": "mirror", "target_vehicle_id": 7, "service": service})),
            Ok(CustomPlan::Move(Move::Mirror {
                target_vehicle_id: 7,
                service: medium()
            }))
        );
        let mut short = service.clone();
        short["fuel"] = json!("short_fill");
        short["short_fill_laps"] = json!(12.5);
        assert_eq!(
            parse(&json!({"plan": "box_opposite", "target_vehicle_id": 7, "service": short})),
            Ok(CustomPlan::Move(Move::BoxOpposite {
                target_vehicle_id: 7,
                service: PitServiceChoice {
                    fuel: FuelTarget::ShortFillLaps(12.5),
                    ..medium()
                }
            }))
        );
        let mut no_laps = service.clone();
        no_laps["fuel"] = json!("short_fill");
        let mut no_compound = service.clone();
        no_compound["compound"] = json!(" ");
        for (input, why) in [
            (json!({"plan": "box_now"}), "service"),
            (json!({"plan": "stop_on_lap", "service": service}), "lap"),
            (
                json!({"plan": "stop_on_lap", "lap": 0, "service": service}),
                "lap",
            ),
            (
                json!({"plan": "box_opposite", "service": service}),
                "target_vehicle_id",
            ),
            (
                json!({"plan": "mirror", "target_vehicle_id": "7", "service": service}),
                "invalid type",
            ),
            (
                json!({"plan": "box_now", "service": no_laps}),
                "short_fill_laps",
            ),
            (
                json!({"plan": "box_now", "service": no_compound}),
                "compound",
            ),
            (json!({"plan": "pit_maybe"}), "pit_maybe"),
            (json!("stay_out"), "invalid type"),
        ] {
            let error = parse(&input).unwrap_err();
            assert!(error.contains(why), "{input}: {error}");
        }
    }

    /// Without a race search (no strategy engine here, as for every sim but LMU's), the tool says
    /// so rather than failing the turn; a bad input says what's wrong first
    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_race_search_the_tool_says_so() {
        let (_dir, engineer) = super::super::tests::race();
        let tool = ScorePlanTool::new(engineer);
        let error = tool
            .handle(json!({"plan": "stay_out"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no race search yet"), "{error}");
        let error = tool
            .handle(json!({"plan": "box_now"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("not a plan: "), "{error}");
    }

    #[test]
    fn score_custom_plan_parses_phases_and_rejects_conflicts() {
        use crate::engineer::strategy::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let parsed = parse(&json!({
            "plan": "stay_out",
            "phases": [
                { "mode": "save_pct", "value": 8.0, "until_lap": 20 },
                { "mode": "push" }
            ]
        }))
        .expect("until_lap phases should parse");
        assert_eq!(
            parsed,
            CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: StintFuelSchedule::Phases(vec![
                    FuelPhase {
                        target: StintFuelTarget::SavePct(8.0),
                        bound: Some(PhaseBound::UntilRaceLap(20)),
                    },
                    FuelPhase {
                        target: StintFuelTarget::Push,
                        bound: None,
                    },
                ]),
            }
        );

        let parsed_laps = parse(&json!({
            "plan": "stay_out",
            "phases": [
                { "mode": "save_pct", "value": 8.0, "laps": 15 },
                { "mode": "push" }
            ]
        }))
        .expect("laps phases should parse");
        assert_eq!(
            parsed_laps,
            CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: StintFuelSchedule::Phases(vec![
                    FuelPhase {
                        target: StintFuelTarget::SavePct(8.0),
                        bound: Some(PhaseBound::StintLaps(15)),
                    },
                    FuelPhase {
                        target: StintFuelTarget::Push,
                        bound: None,
                    },
                ]),
            }
        );

        // Reject phases mixed with save_pct or target_burn, or auto inside phases
        assert!(
            parse(&json!({
                "plan": "stay_out",
                "save_pct": 5.0,
                "phases": [{ "mode": "push" }]
            }))
            .is_err()
        );
        assert!(
            parse(&json!({
                "plan": "stay_out",
                "target_burn": 2.5,
                "phases": [{ "mode": "push" }]
            }))
            .is_err()
        );
        assert!(
            parse(&json!({
                "plan": "stay_out",
                "phases": [
                    { "mode": "auto", "laps": 5 },
                    { "mode": "push" }
                ]
            }))
            .is_err()
        );
    }
}
