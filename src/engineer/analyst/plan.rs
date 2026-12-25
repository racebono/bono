//! The plans the analyst's `score_custom_plan` tool scores: the tool's input read into the strategy
//! engine's `CustomPlan`, `Move` and `PitServiceChoice`, except that a rival is named by its car
//! number until [`CustomPlan::resolve`] maps it to a vehicle id.

use crate::{
    engineer::strategy::{
        Compound, FuelTarget, Move, PitServiceChoice, TyreFit, search::CustomPlan as EnginePlan,
    },
    sim::pit::{CornerMap, Fit},
};
use serde::Deserialize;
use serde_json::Value;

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

/// A plan's `service`, as the model sends it: the same for Hard's `score_custom_plan`
#[derive(Deserialize)]
pub(crate) struct ServiceArgs {
    compound: String,
    change_tyres: bool,
    fuel: FuelArg,
    short_fill_laps: Option<f64>,
    repair_bodywork: bool,
    /// Per corner, the tyre fitted (a used one by its tread), null keeping that corner's; wins
    /// over `compound` and `change_tyres`
    #[serde(default)]
    tyres_by_corner: Option<CornerMap<Fit>>,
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

    /// The rival's car number a `box_opposite` or `mirror` plan names
    pub fn target_car_number(&self) -> Option<&str> {
        match self {
            Self::Move(
                PlanMove::BoxOpposite {
                    target_car_number, ..
                }
                | PlanMove::Mirror {
                    target_car_number, ..
                },
            ) => Some(target_car_number),
            Self::Move(PlanMove::StayOut | PlanMove::BoxNow(_)) | Self::StopOnLap { .. } => None,
        }
    }

    /// The strategy engine's plan, its rival's car number mapped to a vehicle id by `vehicle_id`,
    /// or why it can't be. The number is looked up without the `#` the digest writes before it.
    pub fn resolve(
        self,
        vehicle_id: impl FnOnce(&str) -> Option<i64>,
    ) -> Result<EnginePlan, String> {
        let target = |number: &str| {
            vehicle_id(number.trim().trim_start_matches('#'))
                .ok_or_else(|| format!("no class rival has car number {number}"))
        };
        Ok(match self {
            Self::Move(PlanMove::StayOut) => EnginePlan::Move(Move::StayOut),
            Self::Move(PlanMove::BoxNow(service)) => EnginePlan::Move(Move::BoxNow(service)),
            Self::Move(PlanMove::BoxOpposite {
                target_car_number,
                service,
            }) => EnginePlan::Move(Move::BoxOpposite {
                target_vehicle_id: target(&target_car_number)?,
                service,
            }),
            Self::Move(PlanMove::Mirror {
                target_car_number,
                service,
            }) => EnginePlan::Move(Move::Mirror {
                target_vehicle_id: target(&target_car_number)?,
                service,
            }),
            Self::StopOnLap { lap, service } => EnginePlan::StopOnLap { lap, service },
        })
    }
}

/// The stop a plan boxes for, or why it's missing
pub(crate) fn parse_service(service: Option<ServiceArgs>) -> Result<PitServiceChoice, String> {
    let service = service.ok_or("every plan but stay_out needs service")?;
    if service.tyres_by_corner.is_none() && service.compound.trim().is_empty() {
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
    let tyres = match (&service.tyres_by_corner, service.change_tyres) {
        (Some(corners), _) => {
            let mut tyres: [Option<TyreFit>; 4] = Default::default();
            for (tyre, fit) in tyres.iter_mut().zip(corners.by_corner()) {
                let Some(fit) = fit else { continue };
                let used_tread_pct = match (fit.used, fit.tread_pct) {
                    (false, _) => None,
                    (true, Some(tread)) => Some(tread),
                    (true, None) => {
                        return Err("a used tyre in tyres_by_corner needs tread_pct".into());
                    }
                };
                *tyre = Some(TyreFit {
                    compound: Compound::from_name(&fit.compound),
                    used_tread_pct,
                });
            }
            PitServiceChoice {
                tyres,
                ..PitServiceChoice::keep(fuel)
            }
        }
        (None, true) => PitServiceChoice::new_set(Compound::from_name(&service.compound), fuel),
        (None, false) => PitServiceChoice::keep(fuel),
    };
    Ok(PitServiceChoice {
        repair_bodywork: service.repair_bodywork,
        ..tyres
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_plan_takes_tyres_by_corner() {
        let medium = json!({"compound": "Medium", "used": false, "tread_pct": null});
        let service = |rr: Value| {
            json!({
                "compound": "Wet",
                "change_tyres": true,
                "fuel": "to_flag",
                "repair_bodywork": false,
                "tyres_by_corner": {"fl": medium, "fr": medium, "rl": null, "rr": rr}
            })
        };
        let Ok(CustomPlan::Move(PlanMove::BoxNow(stop))) =
            CustomPlan::parse(&json!({"plan": "box_now", "service": service(Value::Null)}))
        else {
            panic!("not a box now");
        };
        let new = Some(TyreFit {
            compound: Compound::from_name("Medium"),
            used_tread_pct: None,
        });
        assert_eq!(stop.tyres, [new.clone(), new, None, None]);
        // A used tyre names its tread
        let used = json!({"compound": "Medium", "used": true, "tread_pct": null});
        let err =
            CustomPlan::parse(&json!({"plan": "box_now", "service": service(used)})).unwrap_err();
        assert!(err.contains("tread_pct"), "{err}");
    }

    #[test]
    fn score_custom_plan_input_needs_its_conditional_fields() {
        let service = json!({
            "compound": "Medium",
            "change_tyres": true,
            "fuel": "to_flag",
            "repair_bodywork": false
        });
        let medium = PitServiceChoice::new_set(Compound::from_name("Medium"), FuelTarget::ToFlag);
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

    #[test]
    fn a_plan_names_its_rival_by_vehicle_id_for_the_engine() {
        let service = PitServiceChoice {
            repair_bodywork: true,
            ..PitServiceChoice::new_set(Compound::from_name("Wet"), FuelTarget::Full)
        };
        let cars = [("7", 12), ("51", 3)];
        let vehicle_id =
            |number: &str| (cars.iter()).find(|(n, _)| *n == number).map(|(_, id)| *id);
        let mirror = CustomPlan::Move(PlanMove::Mirror {
            target_car_number: "51".into(),
            service: service.clone(),
        });
        assert_eq!(mirror.target_car_number(), Some("51"));
        assert_eq!(
            mirror.resolve(vehicle_id),
            Ok(EnginePlan::Move(Move::Mirror {
                target_vehicle_id: 3,
                service: service.clone()
            }))
        );
        // Written as the digest's RIVALS write it, `#` first
        let opposite = CustomPlan::Move(PlanMove::BoxOpposite {
            target_car_number: "#7".into(),
            service: service.clone(),
        });
        assert_eq!(
            opposite.resolve(vehicle_id),
            Ok(EnginePlan::Move(Move::BoxOpposite {
                target_vehicle_id: 12,
                service: service.clone()
            }))
        );
        // Plans without a rival don't look one up
        let stop = CustomPlan::StopOnLap {
            lap: 30,
            service: service.clone(),
        };
        assert_eq!(stop.target_car_number(), None);
        assert_eq!(
            stop.resolve(|_| unreachable!()),
            Ok(EnginePlan::StopOnLap {
                lap: 30,
                service: service.clone()
            })
        );
        assert_eq!(
            CustomPlan::Move(PlanMove::BoxNow(service.clone())).resolve(|_| unreachable!()),
            Ok(EnginePlan::Move(Move::BoxNow(service.clone())))
        );

        // A car number that isn't a class rival's is the tool's error
        let unknown = CustomPlan::Move(PlanMove::Mirror {
            target_car_number: "99".into(),
            service,
        });
        let error = unknown.resolve(vehicle_id).unwrap_err();
        assert!(
            error.contains("no class rival has car number 99"),
            "{error}"
        );
    }
}
