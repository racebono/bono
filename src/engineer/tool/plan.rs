//! Hard's `score_custom_plan` (`answer::prompt::score_custom_plan_tool_def`): the tool's input read
//! into the strategy engine's `CustomPlan`, scored against its current race search, and answered
//! in words. The input is the analyst's `score_custom_plan`'s, but for naming the rival by vehicle
//! id, as Hard's snapshot does.

use super::{Engineer, derived::custom_plan_text};
use crate::{
    engineer::strategy::{Compound, FuelTarget, Move, PitServiceChoice, search::CustomPlan},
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
        })?;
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

#[derive(Deserialize)]
struct ServiceArgs {
    compound: String,
    change_tyres: bool,
    fuel: FuelArg,
    short_fill_laps: Option<f64>,
    repair_bodywork: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FuelArg {
    ToFlag,
    Full,
    ShortFill,
}

/// The plan in `input`, or why it isn't one. The tool's schema can't say which fields a plan
/// needs, so they're checked here
fn parse(input: &Value) -> Result<CustomPlan, String> {
    let args: PlanArgs = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
    let target = || {
        args.target_vehicle_id
            .ok_or("box_opposite and mirror need target_vehicle_id")
    };
    Ok(match args.plan {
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
    })
}

/// The stop a plan boxes for, or why it's missing
fn parse_service(service: Option<ServiceArgs>) -> Result<PitServiceChoice, String> {
    let service = service.ok_or("every plan but stay_out needs service")?;
    if service.compound.trim().is_empty() {
        return Err("service needs a compound".into());
    }
    let fuel = match service.fuel {
        FuelArg::ToFlag => FuelTarget::ToFlag,
        FuelArg::Full => FuelTarget::Full,
        FuelArg::ShortFill => match service.short_fill_laps {
            Some(laps) if laps >= 1.0 => FuelTarget::ShortFillLaps(laps),
            _ => return Err("short_fill needs short_fill_laps, 1 or more".into()),
        },
    };
    Ok(PitServiceChoice {
        compound: Compound::from_name(&service.compound),
        change_tyres: service.change_tyres,
        fuel,
        repair_bodywork: service.repair_bodywork,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::strategy::{
        LeadDelta,
        search::{CustomPlanResult, Expected},
    };
    use serde_json::json;

    fn medium() -> PitServiceChoice {
        PitServiceChoice {
            compound: Compound::from_name("Medium"),
            change_tyres: true,
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
        }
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

    #[test]
    fn a_scored_plan_reads_as_a_strategy_now_move() {
        let result = CustomPlanResult {
            plan: CustomPlan::StopOnLap {
                lap: 30,
                service: medium(),
            },
            expected: Expected {
                races: 256,
                pos_mean: 3.2,
                pos_p10: 2.0,
                pos_p90: 5.0,
                laps_mean: 41.0,
                time_s_mean: 3712.4,
                time_s_p10: 3700.1,
                time_s_p90: 3725.0,
                p_dry: 0.015,
            },
            vs_leader: Some((
                Move::StayOut,
                LeadDelta {
                    pos_mean: -0.2,
                    pos_se: 0.1,
                    time_s_mean: -2.1,
                    time_s_se: 0.9,
                },
            )),
        };
        assert_eq!(
            custom_plan_text(&result),
            "stay out to lap 30, then box: new Medium, fuel to the flag: P3.2 (P2–P5) in class, \
             41.0 laps, runs dry in 1.5% of races, 3712.4 s (3700.1–3725.0 s) at the flag; ahead \
             of the leading move (stay out) by -0.20 places (±0.10) and -2.1 s (±0.9), over 256 \
             races"
        );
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
}
