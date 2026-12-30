//! Pit-service argument parsing shared by Hard's `score_custom_plan` tool.

use crate::{
    engineer::strategy::{Compound, FuelTarget, PitServiceChoice, TyreFit},
    sim::pit::{CornerMap, Fit},
};
use serde::Deserialize;

/// A plan's `service`, as the model sends it to `score_custom_plan`.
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
    use serde_json::{Value, json};

    fn parse(v: Value) -> Result<PitServiceChoice, String> {
        let args: ServiceArgs = serde_json::from_value(v).map_err(|e| e.to_string())?;
        parse_service(Some(args))
    }

    #[test]
    fn parse_service_takes_tyres_by_corner_and_validates_used_tread() {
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
        let stop = parse(service(Value::Null)).unwrap();
        let new = Some(TyreFit {
            compound: Compound::from_name("Medium"),
            used_tread_pct: None,
        });
        assert_eq!(stop.tyres, [new.clone(), new, None, None]);

        let used = json!({"compound": "Medium", "used": true, "tread_pct": null});
        let err = parse(service(used)).unwrap_err();
        assert!(err.contains("tread_pct"), "{err}");
    }

    #[test]
    fn parse_service_validates_short_fill_and_compound() {
        assert_eq!(
            parse_service(None).unwrap_err(),
            "every plan but stay_out needs service"
        );
        let err = parse(json!({
            "compound": "Medium",
            "change_tyres": true,
            "fuel": "short_fill",
            "repair_bodywork": false
        }))
        .unwrap_err();
        assert!(err.contains("short_fill_laps"), "{err}");

        let short = parse(json!({
            "compound": "Medium",
            "change_tyres": true,
            "fuel": "short_fill",
            "short_fill_laps": 12.5,
            "repair_bodywork": true
        }))
        .unwrap();
        assert_eq!(short.fuel, FuelTarget::ShortFillLaps(12.5));
        assert!(short.repair_bodywork);
    }
}
