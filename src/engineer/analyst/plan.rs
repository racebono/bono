//! The plans the analyst's `score_custom_plan` tool scores, mirroring the strategy engine's
//! `CustomPlan`, `Move`, `PitServiceChoice` and `FuelTarget` until that engine merges here, and
//! the tool's input read into one.

use serde::Deserialize;
use serde_json::Value;

/// How much fuel or virtual energy a stop adds (the strategy engine's `FuelTarget`)
#[derive(Clone, Debug, PartialEq)]
pub enum FuelTarget {
    ToFlag,
    Full,
    /// Enough for this many laps, short of the flag
    ShortFillLaps(f64),
}

/// What a stop does (the strategy engine's `PitServiceChoice`)
#[derive(Clone, Debug, PartialEq)]
pub struct PitServiceChoice {
    /// The compound fitted, or kept when `change_tyres` is false, as the pit menu names it
    pub compound: String,
    /// All four tyres changed, else all four kept
    pub change_tyres: bool,
    pub fuel: FuelTarget,
    pub repair_bodywork: bool,
}

/// Our move for the end of this lap (the strategy engine's `Move`, with a rival named by its car
/// number as the standings show it)
#[derive(Clone, Debug, PartialEq)]
pub enum PlanMove {
    StayOut,
    BoxNow(PitServiceChoice),
    /// Box if the target stays out this lap, else stay out
    BoxOpposite {
        target_car_number: String,
        service: PitServiceChoice,
    },
    /// Box if the target pits this lap, else stay out
    Mirror {
        target_car_number: String,
        service: PitServiceChoice,
    },
}

/// A plan for `score_custom_plan` to score (the strategy engine's `CustomPlan`)
#[derive(Clone, Debug, PartialEq)]
pub enum CustomPlan {
    /// A move for the end of this lap, then the engine's default policy
    Move(PlanMove),
    /// Stay out until the end of `lap` (our own count), box there, then the default policy
    StopOnLap { lap: u32, service: PitServiceChoice },
}

/// `score_custom_plan`'s input, as the model sends it
#[derive(Deserialize)]
struct PlanArgs {
    plan: PlanKind,
    lap: Option<u32>,
    target_car_number: Option<String>,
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

impl CustomPlan {
    /// The plan in `score_custom_plan`'s `input`, or why it isn't one. The tool's schema can't
    /// say which fields a plan needs (`prompt::analyst_tool_schemas`), so they're checked here.
    pub fn parse(input: &Value) -> Result<Self, String> {
        let args: PlanArgs = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
        let target = || match args.target_car_number.clone() {
            Some(number) if !number.trim().is_empty() => Ok(number),
            _ => Err("box_opposite and mirror need target_car_number".to_owned()),
        };
        Ok(match args.plan {
            PlanKind::StayOut => Self::Move(PlanMove::StayOut),
            PlanKind::BoxNow => Self::Move(PlanMove::BoxNow(parse_service(args.service)?)),
            PlanKind::BoxOpposite => Self::Move(PlanMove::BoxOpposite {
                target_car_number: target()?,
                service: parse_service(args.service)?,
            }),
            PlanKind::Mirror => Self::Move(PlanMove::Mirror {
                target_car_number: target()?,
                service: parse_service(args.service)?,
            }),
            PlanKind::StopOnLap => Self::StopOnLap {
                lap: args
                    .lap
                    .filter(|&lap| lap >= 1)
                    .ok_or("stop_on_lap needs lap, 1 or more")?,
                service: parse_service(args.service)?,
            },
        })
    }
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
        compound: service.compound,
        change_tyres: service.change_tyres,
        fuel,
        repair_bodywork: service.repair_bodywork,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn score_custom_plan_input_needs_its_conditional_fields() {
        let service = json!({
            "compound": "Medium",
            "change_tyres": true,
            "fuel": "to_flag",
            "repair_bodywork": false
        });
        let medium = PitServiceChoice {
            compound: "Medium".into(),
            change_tyres: true,
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
        };
        let parse = |input: Value| CustomPlan::parse(&input);
        assert_eq!(
            parse(json!({"plan": "stay_out"})),
            Ok(CustomPlan::Move(PlanMove::StayOut))
        );
        assert_eq!(
            parse(json!({"plan": "box_now", "service": service})),
            Ok(CustomPlan::Move(PlanMove::BoxNow(medium.clone())))
        );
        assert_eq!(
            parse(json!({"plan": "stop_on_lap", "lap": 30, "service": service})),
            Ok(CustomPlan::StopOnLap {
                lap: 30,
                service: medium.clone()
            })
        );
        assert_eq!(
            parse(json!({"plan": "mirror", "target_car_number": "7", "service": service})),
            Ok(CustomPlan::Move(PlanMove::Mirror {
                target_car_number: "7".into(),
                service: medium.clone()
            }))
        );
        let mut short = service.clone();
        short["fuel"] = json!("short_fill");
        short["short_fill_laps"] = json!(12.5);
        assert_eq!(
            parse(json!({"plan": "box_opposite", "target_car_number": "7", "service": short})),
            Ok(CustomPlan::Move(PlanMove::BoxOpposite {
                target_car_number: "7".into(),
                service: PitServiceChoice {
                    fuel: FuelTarget::ShortFillLaps(12.5),
                    ..medium
                }
            }))
        );
        let mut no_laps = service.clone();
        no_laps["fuel"] = json!("short_fill");
        for (input, why) in [
            (json!({"plan": "box_now"}), "service"),
            (json!({"plan": "stop_on_lap", "service": service}), "lap"),
            (
                json!({"plan": "stop_on_lap", "lap": 0, "service": service}),
                "lap",
            ),
            (
                json!({"plan": "box_opposite", "service": service}),
                "target_car_number",
            ),
            (
                json!({"plan": "mirror", "target_car_number": " ", "service": service}),
                "target_car_number",
            ),
            (
                json!({"plan": "box_now", "service": no_laps}),
                "short_fill_laps",
            ),
            (json!({"plan": "pit_maybe"}), "pit_maybe"),
        ] {
            let error = parse(input.clone()).unwrap_err();
            assert!(error.contains(why), "{input}: {error}");
        }
    }
}
