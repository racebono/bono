//! `adjust_strategy` tool: lets Easy, Hard, and BYOK apply confirmed pilot strategy orders
//! directly to `DriverStrategyOrders` inside the strategy engine.

use super::Engineer;
use crate::{
    engineer::strategy::{
        Compound,
        orders::{
            CompoundOrder, DriverStrategyOrders, FuelPhase, MAX_STINT_FUEL_PHASES, PhaseBound,
            StintFuelSchedule, StintFuelTarget, StopLapOrder,
        },
        worker::LiveOrderContext,
    },
    provider::ToolHandler,
};
use anyhow::{anyhow, bail};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Tool applying confirmed pilot strategy directives to `DriverStrategyOrders`.
#[derive(Clone)]
pub struct AdjustStrategyTool {
    tool: Engineer,
}

impl AdjustStrategyTool {
    pub const NAME: &'static str = "adjust_strategy";

    pub fn new(tool: Engineer) -> Self {
        Self { tool }
    }

    pub fn description() -> String {
        "Apply or clear confirmed pilot strategy orders in the strategy engine (adopting Bono's \
         live fuel-saving plan, per-stint constant or multi-phase `phases` fuel schedules, fuel \
         margin in laps, ignoring bodywork damage pace loss, stop lap constraint, or compound \
         preference). Call only on a clear pilot directive or confirmation, never on a question \
         or what-if. Pass null for a field to clear it."
            .into()
    }

    pub fn input_schema() -> Value {
        Self::schema_inner(true)
    }

    /// Restricted schema for Easy / BYOK: fuel targets apply to the current stint only (no
    /// race-wide `default_fuel` or `final_stint_fuel`, and no explicit future `stint` field).
    pub fn stint_only_input_schema() -> Value {
        Self::schema_inner(false)
    }

    fn schema_inner(allow_race_wide: bool) -> Value {
        let mut stint_item_props = serde_json::Map::new();
        if allow_race_wide {
            stint_item_props.insert(
                "stint".into(),
                serde_json::json!({
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based race stint number (defaults to current stint when omitted)."
                }),
            );
        }
        stint_item_props.insert(
            "mode".into(),
            serde_json::json!({
                "type": "string",
                "enum": ["auto", "push", "target_burn", "save_pct", "clear"],
                "description": "Single whole-stint fuel mode (mutually exclusive with phases)."
            }),
        );
        stint_item_props.insert(
            "value".into(),
            serde_json::json!({
                "type": ["number", "null"]
            }),
        );
        stint_item_props.insert("phases".into(), fuel_phases_schema(true));

        let mut props = serde_json::Map::new();
        props.insert(
            "clear_all".into(),
            serde_json::json!({
                "type": "boolean",
                "description": "Reset all driver strategy orders back to engine defaults before applying any other fields."
            }),
        );
        props.insert(
            "accept_save_plan".into(),
            serde_json::json!({
                "type": ["boolean", "null"],
                "description": "true to adopt Bono's live fuel-saving plan across stints without pinning a fixed percentage; false or null to cancel it, or to stop a save Bono started itself."
            }),
        );
        props.insert(
            "stint_fuel".into(),
            serde_json::json!({
                "type": if allow_race_wide {
                    serde_json::json!(["array", "null"])
                } else {
                    serde_json::json!("array")
                },
                "description": if allow_race_wide {
                    "Per-stint fuel schedules keyed by 1-based stint number (omit stint to target current stint). Each item sets either `mode` or multi-phase `phases` (mutually exclusive). Pass null to clear all explicit per-stint targets."
                } else {
                    "Current-stint fuel schedule (applies to this stint only): set either `mode` or multi-phase `phases`. Use [{\"mode\":\"clear\"}] to clear only the current stint."
                },
                "items": {
                    "type": "object",
                    "properties": stint_item_props,
                    "additionalProperties": false
                }
            }),
        );
        if allow_race_wide {
            let fuel_target = serde_json::json!({
                "type": ["object", "null"],
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "push", "target_burn", "save_pct", "clear"],
                        "description": "auto (optional value = max_save_pct), push, target_burn (value = burn/lap in % VE or L), save_pct (value = % below push 0..100), or clear. Mutually exclusive with phases."
                    },
                    "value": {
                        "type": ["number", "null"],
                        "description": "Required for target_burn (> 0) and save_pct (0..100); optional max_save_pct cap for auto."
                    },
                    "phases": fuel_phases_schema(false)
                },
                "additionalProperties": false
            });
            props.insert("final_stint_fuel".into(), fuel_target);
            props.insert(
                "default_fuel".into(),
                serde_json::json!({
                    "type": ["object", "null"],
                    "description": "Race-scoped fallback schedule for stints without an explicit entry; pass null to reset to Auto. Set either mode or stint-relative phases.",
                    "properties": {
                        "mode": {
                            "type": "string",
                            "enum": ["auto", "push", "target_burn", "save_pct"]
                        },
                        "value": {
                            "type": ["number", "null"]
                        },
                        "phases": fuel_phases_schema(false)
                    },
                    "additionalProperties": false
                }),
            );
        }
        props.insert(
            "fuel_margin_laps".into(),
            serde_json::json!({
                "type": ["number", "null"],
                "minimum": 0.0,
                "description": "Race-scoped minimum fuel/VE margin in laps (pass null to restore defaults)."
            }),
        );
        props.insert(
            "ignore_damage_pace_loss".into(),
            serde_json::json!({
                "type": ["boolean", "null"],
                "description": "true to zero bodywork damage pace loss (clears on pit stop or a worse impact); false or null to clear."
            }),
        );
        props.insert(
            "stop_lap".into(),
            serde_json::json!({
                "type": ["object", "null"],
                "description": "Stint-scoped stop lap constraint (min_lap or exact_lap); pass null to clear.",
                "properties": {
                    "min_lap": { "type": "integer", "minimum": 1 },
                    "exact_lap": { "type": "integer", "minimum": 1 }
                },
                "additionalProperties": false
            }),
        );
        props.insert(
            "compound_preference".into(),
            serde_json::json!({
                "type": ["object", "null"],
                "description": "Stint-scoped tyre compound preference or veto (prefer, avoid, or avoid_wet: true); pass null to clear.",
                "properties": {
                    "prefer": { "type": "string" },
                    "avoid": { "type": "string" },
                    "avoid_wet": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
        );
        serde_json::json!({
            "type": "object",
            "properties": props,
            "additionalProperties": false
        })
    }

    async fn run(&self, input: Value) -> anyhow::Result<String> {
        if !self.tool.has_strategy_engine() {
            bail!("strategy orders are only available when the strategy engine is running");
        }
        let args: AdjustArgs =
            serde_json::from_value(input).map_err(|e| anyhow!("invalid strategy orders: {e}"))?;
        let strategy = self.tool.strategy();
        let auto_save_adopted = self.tool.auto_save_adopted();
        let line = self
            .tool
            .modify_orders(|orders, ctx| {
                let current_stint = ctx.current_stint;
                let fresh_snap = strategy
                    .as_ref()
                    .filter(|s| s.root_pit_stops.saturating_add(1) == current_stint);
                let is_final_stint =
                    crate::engineer::strategy::fuel_tracker::active_stay_plan(orders, fresh_snap)
                        .is_some_and(crate::engineer::strategy::fuel_tracker::plan_reaches_flag);
                apply_args(orders, ctx, is_final_stint, auto_save_adopted, args)?;
                Ok(orders.snapshot_line(current_stint))
            })?;
        Ok(match line {
            Some(line) => format!("Driver strategy orders updated: {line}"),
            None => "Driver strategy orders cleared (all defaults).".into(),
        })
    }
}

impl ToolHandler for AdjustStrategyTool {
    type Input = Value;

    fn handle(
        &self,
        input: Value,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
        let tool = self.clone();
        async move { tool.run(input).await }
    }
}

/// Checks whether an `adjust_strategy` tool input carries race-wide or multi-stint fuel fields
/// disallowed on the Easy / BYOK route (`default_fuel`, `final_stint_fuel`, or explicit `stint`
/// numbers in `stint_fuel`).
pub(crate) fn easy_cant_adjust_strategy(input: &Value) -> Option<&'static str> {
    let obj = input.as_object()?;
    if obj.contains_key("default_fuel") || obj.contains_key("final_stint_fuel") {
        return Some(
            "whole-race fuel orders (`default_fuel` / `final_stint_fuel`) require explicit race-wide handling",
        );
    }
    if let Some(stint_fuel) = obj.get("stint_fuel") {
        if stint_fuel.is_null() {
            return Some(
                "clearing all per-stint targets (`stint_fuel: null`) affects future stints; use `stint_fuel: [{\"mode\":\"clear\"}]` to clear only the current stint",
            );
        }
        if let Some(entries) = stint_fuel.as_array()
            && entries.iter().any(|e| {
                e.as_object()
                    .is_some_and(|m| m.get("stint").is_some_and(|v| !v.is_null()))
            })
        {
            return Some(
                "explicit stint numbers in `stint_fuel` are not supported here; omit `stint` to target the current stint",
            );
        }
    }
    None
}

/// Current-stint-only wrapper around [`AdjustStrategyTool`] for Easy / BYOK: rejects race-wide
/// `default_fuel`, `final_stint_fuel`, and explicit `stint` numbers on `stint_fuel` entries.
#[derive(Clone)]
pub struct StintOnlyAdjustStrategyTool(pub AdjustStrategyTool);

impl ToolHandler for StintOnlyAdjustStrategyTool {
    type Input = Value;

    fn handle(
        &self,
        input: Value,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
        let inner = self.0.clone();
        async move {
            if let Some(reason) = easy_cant_adjust_strategy(&input) {
                bail!("{reason}");
            }
            inner.run(input).await
        }
    }
}

/// Three-state JSON merge patch field: absent (`Unchanged`), explicit `null` (`Clear`), or a
/// concrete value (`Set`).
#[derive(Clone, Debug, Default, PartialEq)]
enum Patch<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<T>::deserialize(deserializer)? {
            None => Ok(Self::Clear),
            Some(val) => Ok(Self::Set(val)),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdjustArgs {
    #[serde(default)]
    clear_all: bool,
    #[serde(default)]
    accept_save_plan: Patch<bool>,
    #[serde(default)]
    stint_fuel: Patch<Vec<StintFuelEntry>>,
    #[serde(default)]
    final_stint_fuel: Patch<FuelTargetArg>,
    #[serde(default)]
    default_fuel: Patch<FuelTargetArg>,
    #[serde(default)]
    fuel_margin_laps: Patch<f64>,
    #[serde(default)]
    ignore_damage_pace_loss: Patch<bool>,
    #[serde(default)]
    stop_lap: Patch<StopLapArg>,
    #[serde(default)]
    compound_preference: Patch<CompoundArg>,
}

/// Shared JSON schema for multi-phase `phases` arrays in `adjust_strategy` and `score_custom_plan`.
pub(crate) fn fuel_phases_schema(allow_until_lap: bool) -> Value {
    let mut item_props = serde_json::Map::new();
    item_props.insert(
        "mode".into(),
        serde_json::json!({
            "type": "string",
            "enum": ["push", "save_pct", "target_burn"],
            "description": "Explicit target for this phase (`auto` is only allowed as a whole-stint mode)."
        }),
    );
    item_props.insert(
        "value".into(),
        serde_json::json!({
            "type": ["number", "null"],
            "description": "Required for save_pct (0..100) and target_burn (> 0); omit for push."
        }),
    );
    if allow_until_lap {
        item_props.insert(
            "until_lap".into(),
            serde_json::json!({
                "type": "integer",
                "minimum": 1,
                "description": "Exclusive 1-based race lap on which the next phase starts (current stint only; mutually exclusive with laps)."
            }),
        );
    }
    item_props.insert(
        "laps".into(),
        serde_json::json!({
            "type": "integer",
            "minimum": 1,
            "description": "Duration of this phase in laps (required on every non-final phase when until_lap is omitted)."
        }),
    );
    serde_json::json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_STINT_FUEL_PHASES,
        "description": if allow_until_lap {
            "Ordered 1..=4 explicit fuel phases within a stint (e.g. save-then-push or push-then-save). Every phase except the last needs `until_lap` (exclusive lap the next phase begins on, current stint only) or `laps` (duration); the last phase takes neither."
        } else {
            "Ordered 1..=4 explicit fuel phases within a stint using stint-relative `laps` durations on every phase except the last (which takes no bound)."
        },
        "items": {
            "type": "object",
            "properties": item_props,
            "required": ["mode"],
            "additionalProperties": false
        }
    })
}

/// One phase entry deserialized from `phases` in `adjust_strategy` or `score_custom_plan`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FuelPhaseArg {
    pub mode: PhaseFuelMode,
    pub value: Option<f64>,
    pub until_lap: Option<u32>,
    pub laps: Option<u32>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PhaseFuelMode {
    Push,
    TargetBurn,
    SavePct,
}

#[derive(Clone, Copy)]
pub(crate) enum PhaseScope {
    CurrentStint { current_lap: u32, lap_fraction: f64 },
    FutureStint,
    WhatIf,
}

/// Shared validator/parser for `phases` arrays in `adjust_strategy` and `score_custom_plan`.
pub(crate) fn parse_fuel_phases(
    phases: Vec<FuelPhaseArg>,
    scope: PhaseScope,
) -> anyhow::Result<StintFuelSchedule> {
    if phases.is_empty() || phases.len() > MAX_STINT_FUEL_PHASES {
        bail!("phases must contain between 1 and {MAX_STINT_FUEL_PHASES} entries");
    }
    let mut parsed = Vec::with_capacity(phases.len());
    let mut prev_until: Option<u32> = None;
    let mut cursor: u32 = match scope {
        PhaseScope::CurrentStint {
            current_lap,
            lap_fraction,
        } => {
            let base = current_lap.max(1);
            if lap_fraction < 0.5 {
                base
            } else {
                base.saturating_add(1)
            }
        }
        PhaseScope::FutureStint | PhaseScope::WhatIf => 1,
    };

    for (idx, p) in phases.iter().enumerate() {
        let target = match p.mode {
            PhaseFuelMode::Push => {
                if p.value.is_some() {
                    bail!("push phase must not specify value");
                }
                StintFuelTarget::Push
            }
            PhaseFuelMode::SavePct => {
                let pct = p
                    .value
                    .ok_or_else(|| anyhow!("save_pct phase requires value in 0..100"))?;
                if !pct.is_finite() || !(0.0..100.0).contains(&pct) {
                    bail!("save_pct value must be between 0 and 100");
                }
                StintFuelTarget::SavePct(pct)
            }
            PhaseFuelMode::TargetBurn => {
                let burn = p
                    .value
                    .ok_or_else(|| anyhow!("target_burn phase requires value > 0"))?;
                if !burn.is_finite() || burn <= 0.0 {
                    bail!("target_burn value must be > 0");
                }
                StintFuelTarget::TargetBurn(burn)
            }
        };
        let is_last = idx + 1 == phases.len();
        let bound = if is_last {
            if p.until_lap.is_some() || p.laps.is_some() {
                bail!("the final phase must not specify until_lap or laps");
            }
            None
        } else {
            match (p.until_lap, p.laps) {
                (Some(_), Some(_)) => {
                    bail!("specify at most one of until_lap or laps on a phase")
                }
                (None, None) => {
                    bail!("every phase except the last must specify until_lap or laps")
                }
                (Some(end), None) => match scope {
                    PhaseScope::FutureStint => {
                        bail!(
                            "until_lap is only allowed on the current stint; use laps for future, final, or default stint phases"
                        );
                    }
                    PhaseScope::CurrentStint { current_lap, .. } => {
                        let min_lap = current_lap.max(1);
                        if end <= min_lap {
                            bail!(
                                "until_lap ({end}) must be greater than current lap ({min_lap})"
                            );
                        }
                        if prev_until.is_some_and(|prev| end <= prev) {
                            bail!("phase until_lap boundaries must be strictly increasing");
                        }
                        prev_until = Some(end);
                        cursor = end;
                        Some(PhaseBound::UntilRaceLap(end))
                    }
                    PhaseScope::WhatIf => {
                        if end < 1 {
                            bail!("until_lap must be >= 1");
                        }
                        if prev_until.is_some_and(|prev| end <= prev) {
                            bail!("phase until_lap boundaries must be strictly increasing");
                        }
                        prev_until = Some(end);
                        Some(PhaseBound::UntilRaceLap(end))
                    }
                },
                (None, Some(dur)) => {
                    if dur < 1 {
                        bail!("phase laps must be >= 1");
                    }
                    match scope {
                        PhaseScope::CurrentStint { current_lap, .. } => {
                            let end = cursor.saturating_add(dur);
                            if end <= current_lap {
                                bail!("phase end lap ({end}) must be greater than current lap ({current_lap})");
                            }
                            if prev_until.is_some_and(|prev| end <= prev) {
                                bail!("phase boundaries must be strictly increasing");
                            }
                            prev_until = Some(end);
                            cursor = end;
                            Some(PhaseBound::UntilRaceLap(end))
                        }
                        PhaseScope::FutureStint | PhaseScope::WhatIf => {
                            Some(PhaseBound::StintLaps(dur))
                        }
                    }
                }
            }
        };
        parsed.push(FuelPhase { target, bound });
    }
    StintFuelSchedule::phases(parsed).map_err(|e| anyhow!("{e}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StintFuelEntry {
    stint: Option<u32>,
    mode: Option<FuelMode>,
    value: Option<f64>,
    phases: Option<Vec<FuelPhaseArg>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FuelTargetArg {
    mode: Option<FuelMode>,
    value: Option<f64>,
    phases: Option<Vec<FuelPhaseArg>>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FuelMode {
    Auto,
    Push,
    TargetBurn,
    SavePct,
    Clear,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopLapArg {
    min_lap: Option<u32>,
    exact_lap: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompoundArg {
    prefer: Option<String>,
    avoid: Option<String>,
    avoid_wet: Option<bool>,
}

fn parse_fuel_target(mode: FuelMode, value: Option<f64>) -> anyhow::Result<Option<StintFuelTarget>> {
    match mode {
        FuelMode::Clear => Ok(None),
        FuelMode::Push => Ok(Some(StintFuelTarget::Push)),
        FuelMode::Auto => {
            if let Some(max) = value
                && (!max.is_finite() || !(0.0..100.0).contains(&max))
            {
                bail!("auto max_save_pct must be between 0 and 100");
            }
            Ok(Some(StintFuelTarget::Auto {
                max_save_pct: value,
            }))
        }
        FuelMode::TargetBurn => {
            let burn = value.ok_or_else(|| anyhow!("target_burn requires value > 0"))?;
            if !burn.is_finite() || burn <= 0.0 {
                bail!("target_burn value must be > 0");
            }
            Ok(Some(StintFuelTarget::TargetBurn(burn)))
        }
        FuelMode::SavePct => {
            let pct = value.ok_or_else(|| anyhow!("save_pct requires value in 0..100"))?;
            if !pct.is_finite() || !(0.0..100.0).contains(&pct) {
                bail!("save_pct value must be between 0 and 100");
            }
            Ok(Some(StintFuelTarget::SavePct(pct)))
        }
    }
}

fn parse_schedule_arg(
    mode: Option<FuelMode>,
    value: Option<f64>,
    phases: Option<Vec<FuelPhaseArg>>,
    scope: PhaseScope,
) -> anyhow::Result<Option<StintFuelSchedule>> {
    match (mode, phases) {
        (Some(_), Some(_)) => bail!("specify either mode or phases, not both"),
        (None, None) => bail!("specify either mode or phases"),
        (Some(m), None) => Ok(parse_fuel_target(m, value)?.map(StintFuelSchedule::from)),
        (None, Some(ph)) => {
            if value.is_some() {
                bail!("value cannot be used alongside phases");
            }
            Ok(Some(parse_fuel_phases(ph, scope)?))
        }
    }
}

fn apply_args(
    orders: &mut DriverStrategyOrders,
    ctx: LiveOrderContext,
    is_final_stint: bool,
    auto_save_adopted: bool,
    args: AdjustArgs,
) -> anyhow::Result<()> {
    let current_stint = ctx.current_stint;
    let live_damage = ctx.live_damage;
    let bono_started_save = auto_save_adopted && !orders.accept_save_plan;
    if args.clear_all {
        *orders = DriverStrategyOrders::default();
    }
    let mut current_stint_fuel_set = false;
    let default_fuel_set = matches!(
        args.default_fuel,
        Patch::Set(ref arg)
            if arg.phases.is_some()
                || (!matches!(arg.mode, Some(FuelMode::Clear))
                    && !(matches!(arg.mode, Some(FuelMode::Auto)) && arg.value.is_none()))
    );
    let final_stint_fuel_set = matches!(
        args.final_stint_fuel,
        Patch::Set(ref arg) if arg.phases.is_some() || !matches!(arg.mode, Some(FuelMode::Clear))
    );
    match args.stint_fuel {
        Patch::Unchanged => {}
        Patch::Clear => orders.stint_fuel.clear(),
        Patch::Set(entries) => {
            for entry in entries {
                let stint = entry.stint.unwrap_or(current_stint);
                if stint < 1 {
                    bail!("stint must be >= 1");
                }
                let scope = if stint == current_stint {
                    PhaseScope::CurrentStint {
                        current_lap: ctx.current_lap,
                        lap_fraction: ctx.lap_fraction,
                    }
                } else {
                    PhaseScope::FutureStint
                };
                match parse_schedule_arg(entry.mode, entry.value, entry.phases, scope)? {
                    Some(schedule) => {
                        if stint == current_stint {
                            current_stint_fuel_set = true;
                        }
                        orders.stint_fuel.insert(stint, schedule);
                    }
                    None => {
                        if stint == current_stint {
                            current_stint_fuel_set = false;
                        }
                        orders.stint_fuel.remove(&stint);
                    }
                }
            }
        }
    }
    match args.final_stint_fuel {
        Patch::Unchanged => {}
        Patch::Clear => orders.final_stint_fuel = None,
        Patch::Set(arg) => {
            orders.final_stint_fuel =
                parse_schedule_arg(arg.mode, arg.value, arg.phases, PhaseScope::FutureStint)?;
        }
    }
    match args.default_fuel {
        Patch::Unchanged => {}
        Patch::Clear => orders.default_fuel = StintFuelSchedule::default(),
        Patch::Set(arg) => {
            orders.default_fuel =
                parse_schedule_arg(arg.mode, arg.value, arg.phases, PhaseScope::FutureStint)?
                    .unwrap_or_default();
        }
    }
    let default_governs_stint = !is_final_stint || orders.final_stint_fuel.is_none();
    let race_wide_replaces_pin = (default_fuel_set && default_governs_stint)
        || (final_stint_fuel_set
            && (is_final_stint
                || matches!(
                    orders.default_fuel,
                    StintFuelSchedule::Constant(StintFuelTarget::Auto { .. })
                )));
    let bare_auto = StintFuelSchedule::Constant(StintFuelTarget::Auto { max_save_pct: None });
    match args.accept_save_plan {
        Patch::Unchanged => {
            // If race-wide default/final fuel was explicitly updated without explicitly setting
            // current_stint fuel or enabling accept_save_plan, clear a synthetic bare Auto
            // override on current_stint so the new race-wide order takes effect immediately
            // (unless the updated field does not govern current_stint and clearing would expose
            // an older race-wide pin).
            if !current_stint_fuel_set
                && race_wide_replaces_pin
                && orders.stint_fuel.get(&current_stint) == Some(&bare_auto)
            {
                orders.stint_fuel.remove(&current_stint);
            }
        }
        Patch::Clear | Patch::Set(false) => {
            orders.accept_save_plan = false;
            if !current_stint_fuel_set && orders.stint_fuel.get(&current_stint) == Some(&bare_auto) {
                orders.stint_fuel.remove(&current_stint);
            }
            // Bono started the running save itself, so there is no acceptance to clear: only a
            // Push order stops it.
            if bono_started_save
                && !current_stint_fuel_set
                && matches!(
                    orders.resolve_stint_target(current_stint, is_final_stint),
                    StintFuelTarget::Auto { .. }
                )
            {
                orders
                    .stint_fuel
                    .insert(current_stint, StintFuelTarget::Push.into());
            }
        }
        Patch::Set(true) => {
            orders.accept_save_plan = true;
            // Clear any stale current-stint fuel pin (e.g. a weak SavePct or Push after
            // WeakSaveOrder / OrderConflict / AutoBackoff) unless this call explicitly sets a
            // target on current_stint alongside accept_save_plan. If a race-wide default_fuel /
            // final_stint_fuel pin still resolves non-Auto on this stint, override the current
            // stint to Auto so the accepted live save plan actually takes effect.
            if !current_stint_fuel_set {
                orders.stint_fuel.remove(&current_stint);
                let still_pinned = !matches!(
                    orders.resolve_stint_target(current_stint, false),
                    StintFuelTarget::Auto { .. }
                ) || !matches!(
                    orders.resolve_stint_target(current_stint, true),
                    StintFuelTarget::Auto { .. }
                );
                if !race_wide_replaces_pin && still_pinned {
                    orders.stint_fuel.insert(current_stint, bare_auto);
                }
            }
        }
    }
    match args.fuel_margin_laps {
        Patch::Unchanged => {}
        Patch::Clear => orders.fuel_margin_laps = None,
        Patch::Set(margin) => {
            if !margin.is_finite() || !(0.0..=5.0).contains(&margin) {
                bail!("fuel_margin_laps must be between 0 and 5");
            }
            orders.fuel_margin_laps = Some(margin);
        }
    }
    match args.ignore_damage_pace_loss {
        Patch::Unchanged => {}
        Patch::Clear | Patch::Set(false) => orders.ignore_damage_pace_loss = None,
        Patch::Set(true) => orders.ignore_damage_pace_loss = Some(live_damage),
    }
    match args.stop_lap {
        Patch::Unchanged => {}
        Patch::Clear => orders.stop_lap = None,
        Patch::Set(arg) => match (arg.min_lap, arg.exact_lap) {
            (Some(lap), None) if lap >= 1 => orders.stop_lap = Some(StopLapOrder::MinLap(lap)),
            (None, Some(lap)) if lap >= 1 => orders.stop_lap = Some(StopLapOrder::ExactLap(lap)),
            _ => bail!("stop_lap requires exactly one of min_lap (>= 1) or exact_lap (>= 1)"),
        },
    }
    match args.compound_preference {
        Patch::Unchanged => {}
        Patch::Clear => orders.compound_preference = None,
        Patch::Set(arg) => {
            let prefer = arg.prefer.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
            let avoid = arg.avoid.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
            let avoid_wet = arg.avoid_wet.unwrap_or(false);
            let count = usize::from(prefer.is_some())
                + usize::from(avoid.is_some())
                + usize::from(avoid_wet);
            if count != 1 {
                bail!(
                    "compound_preference requires exactly one of prefer, avoid, or avoid_wet: true"
                );
            }
            orders.compound_preference = if let Some(name) = prefer {
                Some(CompoundOrder::Prefer(Compound::from_name(&name)))
            } else if let Some(name) = avoid {
                Some(CompoundOrder::Avoid(Compound::from_name(&name)))
            } else {
                Some(CompoundOrder::AvoidWet)
            };
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::strategy::{
        Compound,
        orders::{CompoundOrder, StintFuelTarget, StopLapOrder},
        search::SearchConfig,
    };
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread")]
    async fn adjust_strategy_tool_updates_orders_and_clears_fields() {
        use crate::sqlite::{Database, pool::Pool};
        use std::{num::NonZeroUsize, sync::Arc};

        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("none.db"))),
            one,
            one,
        );
        let engineer = Engineer::with_search(pool, None, SearchConfig::default());
        let tool = AdjustStrategyTool::new(engineer.clone());

        let out = tool
            .handle(json!({
                "stint_fuel": [
                    { "stint": 1, "mode": "target_burn", "value": 3.3 },
                    { "stint": 2, "mode": "push" }
                ],
                "final_stint_fuel": { "mode": "push" },
                "fuel_margin_laps": 0.5,
                "ignore_damage_pace_loss": true,
                "stop_lap": { "exact_lap": 29 },
                "compound_preference": { "prefer": "Hard" }
            }))
            .await
            .expect("first update should succeed");
        assert!(out.contains("stint 1"), "{out}");

        let orders = engineer.orders();
        assert_eq!(
            orders.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::TargetBurn(3.3)))
        );
        assert_eq!(
            orders.stint_fuel.get(&2),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::Push))
        );
        assert_eq!(
            orders.final_stint_fuel,
            Some(StintFuelSchedule::Constant(StintFuelTarget::Push))
        );
        assert_eq!(orders.fuel_margin_laps, Some(0.5));
        assert!(orders.ignore_damage_pace_loss.is_some());
        assert_eq!(orders.stop_lap, Some(StopLapOrder::ExactLap(29)));
        assert_eq!(
            orders.compound_preference,
            Some(CompoundOrder::Prefer(Compound::from_name("Hard")))
        );

        tool.handle(json!({
            "stop_lap": null,
            "compound_preference": { "avoid_wet": true },
            "ignore_damage_pace_loss": false
        }))
        .await
        .expect("clearing stop_lap should succeed");

        let orders = engineer.orders();
        assert_eq!(orders.stop_lap, None);
        assert_eq!(orders.ignore_damage_pace_loss, None);
        assert_eq!(orders.compound_preference, Some(CompoundOrder::AvoidWet));
        assert_eq!(orders.fuel_margin_laps, Some(0.5));

        let err = tool
            .handle(json!({ "fuel_margin_laps": 6.0 }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("fuel_margin_laps"),
            "oversized margin > 5.0 should be rejected: {err:#}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stint_only_adjust_strategy_applies_to_current_stint_and_rejects_race_wide_fields() {
        use crate::sqlite::{Database, pool::Pool};
        use std::{num::NonZeroUsize, sync::Arc};

        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("none.db"))),
            one,
            one,
        );
        let engineer = Engineer::with_search(pool, None, SearchConfig::default());
        let tool = StintOnlyAdjustStrategyTool(AdjustStrategyTool::new(engineer.clone()));

        // Valid current-stint push order leaves `default_fuel` at `Auto`.
        tool.handle(json!({ "stint_fuel": [{ "mode": "push" }] }))
            .await
            .expect("current-stint push should succeed");
        let mut orders = engineer.orders();
        assert_eq!(
            orders.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::Push))
        );
        assert_eq!(orders.default_fuel, StintFuelSchedule::default());
        assert_eq!(orders.final_stint_fuel, None);

        // After pit stop into stint 2, stint 1 clears and stint 2 resolves to Auto.
        orders.on_pit_stop_finished(2);
        assert_eq!(orders.resolve_stint_target(2, true), StintFuelTarget::default());

        // Race-wide fields, `stint_fuel: null`, and explicit future-stint numbers are rejected.
        for bad in [
            json!({ "default_fuel": { "mode": "push" } }),
            json!({ "final_stint_fuel": { "mode": "push" } }),
            json!({ "stint_fuel": [{ "stint": 2, "mode": "push" }] }),
            json!({ "stint_fuel": null }),
        ] {
            assert!(
                tool.handle(bad.clone()).await.is_err(),
                "StintOnlyAdjustStrategyTool must reject {bad}"
            );
        }

        // Clearing only the current stint via `[{"mode":"clear"}]` preserves future stints set by Hard.
        AdjustStrategyTool::new(engineer.clone())
            .handle(json!({
                "stint_fuel": [
                    { "stint": 1, "mode": "push" },
                    { "stint": 2, "mode": "save_pct", "value": 4.0 }
                ]
            }))
            .await
            .unwrap();
        assert!(tool.handle(json!({ "stint_fuel": null })).await.is_err());
        assert_eq!(
            engineer.orders().stint_fuel.get(&2),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::SavePct(4.0))),
            "rejected stint_fuel: null must leave future stints intact"
        );
        tool.handle(json!({ "stint_fuel": [{ "mode": "clear" }] }))
            .await
            .expect("clearing current stint only must succeed");
        let after = engineer.orders();
        assert_eq!(after.stint_fuel.get(&1), None);
        assert_eq!(
            after.stint_fuel.get(&2),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::SavePct(4.0))),
            "current-stint clear must leave future stints intact"
        );
        assert_eq!(
            AdjustStrategyTool::stint_only_input_schema()["properties"]["stint_fuel"]["type"],
            json!("array")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stint_only_adjust_strategy_accepts_and_clears_accept_save_plan() {
        use crate::sqlite::{Database, pool::Pool};
        use std::{num::NonZeroUsize, sync::Arc};

        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("none.db"))),
            one,
            one,
        );
        let engineer = Engineer::with_search(pool, None, SearchConfig::default());
        let tool = StintOnlyAdjustStrategyTool(AdjustStrategyTool::new(engineer.clone()));

        assert!(
            AdjustStrategyTool::stint_only_input_schema()["properties"]
                .get("accept_save_plan")
                .is_some(),
            "Easy schema must expose accept_save_plan"
        );
        assert!(
            AdjustStrategyTool::input_schema()["properties"]
                .get("accept_save_plan")
                .is_some(),
            "Hard schema must expose accept_save_plan"
        );

        let out = tool
            .handle(json!({ "accept_save_plan": true }))
            .await
            .expect("Easy must be able to set accept_save_plan");
        assert!(out.contains("accept save plan"), "{out}");
        let orders = engineer.orders();
        assert!(orders.accept_save_plan);
        assert!(orders.stint_fuel.is_empty());

        // Explicit current-stint Push leaves accept_save_plan intact while overriding stint 1.
        tool.handle(json!({ "stint_fuel": [{ "mode": "push" }] }))
            .await
            .expect("current-stint push should succeed");
        let orders = engineer.orders();
        assert!(orders.accept_save_plan);
        assert_eq!(orders.resolve_stint_target(1, false), StintFuelTarget::Push);

        // Bono calling off the save ends the acceptance and leaves the other orders alone.
        let before = engineer.orders();
        engineer.call_off_save();
        let after = engineer.orders();
        assert!(!after.accept_save_plan);
        assert_eq!(after.stint_fuel, before.stint_fuel);
        tool.handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();

        // False clears accept_save_plan.
        tool.handle(json!({ "accept_save_plan": false }))
            .await
            .expect("clearing accept_save_plan with false should succeed");
        assert!(!engineer.orders().accept_save_plan);

        // Re-set then clear via clear_all.
        tool.handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        assert!(engineer.orders().accept_save_plan);
        tool.handle(json!({ "clear_all": true })).await.unwrap();
        assert!(!engineer.orders().accept_save_plan);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accept_save_plan_clears_stale_current_stint_fuel_order_when_stint_fuel_unchanged() {
        use crate::sqlite::{Database, pool::Pool};
        use std::{num::NonZeroUsize, sync::Arc};

        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("none.db"))),
            one,
            one,
        );
        let engineer = Engineer::with_search(pool, None, SearchConfig::default());
        let tool = StintOnlyAdjustStrategyTool(AdjustStrategyTool::new(engineer.clone()));

        // Pilot previously pinned a weak save target (3.9%) on stint 1.
        tool.handle(json!({ "stint_fuel": [{ "mode": "save_pct", "value": 3.9 }] }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::SavePct(3.9)
        );

        // Pilot then says "ok, run your live save plan" -> accept_save_plan: true with no stint_fuel
        // must clear the stale stint 1 pin so the live plan takes effect immediately.
        tool.handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        let orders = engineer.orders();
        assert!(orders.accept_save_plan);
        assert_eq!(
            orders.resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "stale stint_fuel pin must not shadow accept_save_plan: {orders:?}"
        );

        // Even when a race-wide default_fuel = Push is set, accept_save_plan: true must unblock
        // the current stint to Auto so the accepted live save plan actually runs!
        let hard_tool = AdjustStrategyTool::new(engineer.clone());
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" }, "accept_save_plan": false }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::Push
        );
        tool.handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        let orders_after = engineer.orders();
        assert!(orders_after.accept_save_plan);
        assert_eq!(
            orders_after.resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "race-wide default_fuel=Push must not silently shadow accept_save_plan on current stint: {orders_after:?}"
        );

        // Cancelling accept_save_plan must remove the temporary Auto stint pin so the prior
        // race-wide default_fuel=Push is restored for the current stint!
        tool.handle(json!({ "accept_save_plan": false }))
            .await
            .unwrap();
        let orders_cancelled = engineer.orders();
        assert!(!orders_cancelled.accept_save_plan);
        assert_eq!(
            orders_cancelled.resolve_stint_target(1, false),
            StintFuelTarget::Push,
            "cancelling accept_save_plan must restore race-wide default_fuel=Push on current stint: {orders_cancelled:?}"
        );

        // Re-accepting (re-inserting Auto pin) then explicitly setting default_fuel=Push again
        // without accept_save_plan/stint_fuel must also restore Push on the current stint!
        tool.handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::default()
        );
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::Push,
            "explicit default_fuel=Push must clear synthetic current-stint Auto pin"
        );

        // Passing accept_save_plan: true together with final_stint_fuel: push in the SAME call
        // must NOT insert a synthetic current-stint Auto pin that shadows final_stint_fuel!
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({
                "accept_save_plan": true,
                "final_stint_fuel": { "mode": "push" }
            }))
            .await
            .unwrap();
        let orders_combo = engineer.orders();
        assert!(orders_combo.accept_save_plan);
        assert!(
            orders_combo.stint_fuel.is_empty(),
            "same-call accept_save_plan + final_stint_fuel must not inject synthetic stint_fuel pin: {orders_combo:?}"
        );
        assert_eq!(
            orders_combo.resolve_stint_target(1, true),
            StintFuelTarget::Push,
            "final_stint_fuel=Push set alongside accept_save_plan must stay Push on final stint: {orders_combo:?}"
        );

        // When default_fuel is ALREADY Push, setting final_stint_fuel=Push (either in the same
        // call as accept_save_plan: true or in a follow-up call) must NOT disable saving on
        // non-final stint 1!
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({
                "accept_save_plan": true,
                "final_stint_fuel": { "mode": "push" }
            }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "same-call accept_save_plan + final_stint_fuel under prior default_fuel=Push must keep stint 1 Auto"
        );

        // Two-call sequence: default_fuel=Push -> accept_save_plan=true -> final_stint_fuel=Push.
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        tool.handle(json!({ "accept_save_plan": true })).await.unwrap();
        hard_tool
            .handle(json!({ "final_stint_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "follow-up final_stint_fuel=Push under prior default_fuel=Push must not expose Push on non-final stint 1"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn final_stint_fuel_clears_or_skips_synthetic_auto_pin_on_final_stint() {
        use crate::engineer::strategy::{
            Move, WakeEvent,
            search::{Expected, PlanSummary, StrategySnapshot},
        };
        use crate::sqlite::{Database, pool::Pool};
        use std::{num::NonZeroUsize, sync::Arc};

        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("none.db"))),
            one,
            one,
        );
        let engineer = Engineer::with_search(pool, None, SearchConfig::default());
        let hard_tool = AdjustStrategyTool::new(engineer.clone());
        let easy_tool = StintOnlyAdjustStrategyTool(AdjustStrategyTool::new(engineer.clone()));

        let final_stint_snap = StrategySnapshot {
            at_s: 2800.0,
            root_lap: 31,
            root_pit_stops: 1, // stint 2
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 1,
            plans: vec![PlanSummary {
                r#move: Move::StayOut,
                rank: 1,
                expected: Expected {
                    races: 256,
                    pos_mean: 3.0,
                    pos_p10: 2.0,
                    pos_p90: 4.0,
                    laps_mean: 57.0,
                    stops_mean: 0.0,
                    time_s_mean: 5400.0,
                    time_s_p10: 5390.0,
                    time_s_p90: 5410.0,
                    p_dry: 0.0,
                    p_out_of_tyres: 0.0,
                },
                lead_over_next: None,
                lead_over_distinct_call: None,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }],
            advisory_save: None,
            rivals: Vec::new(),
        };
        engineer.set_strategy_and_stint_for_test(2, final_stint_snap.clone());

        // 1. Two-call sequence on final stint 2: default_fuel=Push -> accept_save_plan=true ->
        //    final_stint_fuel=Push must clear the synthetic Auto pin so stint 2 becomes Push!
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        easy_tool
            .handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(2, true),
            StintFuelTarget::default()
        );
        hard_tool
            .handle(json!({ "final_stint_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(2, true),
            StintFuelTarget::Push,
            "follow-up final_stint_fuel=Push on final stint 2 must clear synthetic Auto pin"
        );

        // 2. Same-call sequence on final stint 2: default_fuel=Push already set ->
        //    { accept_save_plan: true, final_stint_fuel: save_pct 4 } must NOT shadow save_pct 4!
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({
                "accept_save_plan": true,
                "final_stint_fuel": { "mode": "save_pct", "value": 4.0 }
            }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(2, true),
            StintFuelTarget::SavePct(4.0),
            "same-call accept_save_plan + final_stint_fuel=SavePct(4) on final stint 2 must not be shadowed"
        );

        // 3. Stale stint-1 snapshot (root_pit_stops: 0 while current_stint == 2) must NOT treat
        //    stint 2 as final and expose default_fuel=Push.
        let mut stale_snap = final_stint_snap.clone();
        stale_snap.root_pit_stops = 0;
        engineer.set_strategy_and_stint_for_test(2, stale_snap);
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        easy_tool
            .handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({ "final_stint_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(2, false),
            StintFuelTarget::default(),
            "stale stint-1 snapshot must not clear non-final synthetic Auto pin on stint 2"
        );

        // 4. Clearing final_stint_fuel via `{"mode": "clear"}` on final stint 2 under
        //    default_fuel=Push must behave identically to `null` (preserving the synthetic Auto
        //    pin in both two-call and same-call flows so default_fuel=Push does not shadow
        //    accept_save_plan).
        engineer.set_strategy_and_stint_for_test(2, final_stint_snap.clone());
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({
                "default_fuel": { "mode": "push" },
                "final_stint_fuel": { "mode": "save_pct", "value": 4.0 }
            }))
            .await
            .unwrap();
        easy_tool
            .handle(json!({ "accept_save_plan": true }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({ "final_stint_fuel": { "mode": "clear" } }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(2, true),
            StintFuelTarget::default(),
            "follow-up final_stint_fuel clear on final stint 2 must preserve synthetic Auto pin over default_fuel=Push"
        );

        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({
                "default_fuel": { "mode": "push" },
                "final_stint_fuel": { "mode": "push" }
            }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({
                "accept_save_plan": true,
                "final_stint_fuel": { "mode": "clear" }
            }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(2, true),
            StintFuelTarget::default(),
            "same-call accept_save_plan + final_stint_fuel clear on final stint 2 must keep stint 2 Auto over default_fuel=Push"
        );

        // 5. On final stint 2 with final_stint_fuel set, updating/resetting default_fuel
        //    (`auto`, `clear`, or `push`) must NOT clear/skip the synthetic Auto pin and expose
        //    the older final_stint_fuel!
        for mode in ["auto", "clear", "push"] {
            // Two-call
            hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
            hard_tool
                .handle(json!({
                    "default_fuel": { "mode": "push" },
                    "final_stint_fuel": { "mode": "save_pct", "value": 4.0 }
                }))
                .await
                .unwrap();
            easy_tool
                .handle(json!({ "accept_save_plan": true }))
                .await
                .unwrap();
            hard_tool
                .handle(json!({ "default_fuel": { "mode": mode } }))
                .await
                .unwrap();
            assert_eq!(
                engineer.orders().resolve_stint_target(2, true),
                StintFuelTarget::default(),
                "follow-up default_fuel={mode} on final stint 2 must not expose older final_stint_fuel"
            );

            // Same-call
            hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
            hard_tool
                .handle(json!({
                    "default_fuel": { "mode": "push" },
                    "final_stint_fuel": { "mode": "push" }
                }))
                .await
                .unwrap();
            hard_tool
                .handle(json!({
                    "accept_save_plan": true,
                    "default_fuel": { "mode": mode }
                }))
                .await
                .unwrap();
            assert_eq!(
                engineer.orders().resolve_stint_target(2, true),
                StintFuelTarget::default(),
                "same-call accept_save_plan + default_fuel={mode} on final stint 2 must not expose older final_stint_fuel=Push"
            );
        }

        // 6. Passing `stint_fuel` clear (`[{"mode": "clear"}]` or `null`) or a future-stint entry
        //    alongside `accept_save_plan: true` must still clear/unpin `current_stint` over
        //    `default_fuel = Push` or a stale current-stint `SavePct`!
        let mut non_final_snap = final_stint_snap;
        non_final_snap.root_pit_stops = 0; // stint 1
        non_final_snap.plans[0].follows = Some(crate::engineer::strategy::search::StopForecast {
            share: 0.99,
            lap_p10: 28,
            lap_median: 29,
            lap_p90: 30,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: crate::engineer::strategy::search::StopTyreAction::Keep,
        });
        engineer.set_strategy_and_stint_for_test(1, non_final_snap);

        // 6a. Clear current stint + accept_save_plan under default_fuel=Push
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({
                "default_fuel": { "mode": "push" },
                "stint_fuel": [{ "stint": 1, "mode": "save_pct", "value": 3.9 }]
            }))
            .await
            .unwrap();
        easy_tool
            .handle(json!({
                "accept_save_plan": true,
                "stint_fuel": [{ "mode": "clear" }]
            }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "accept_save_plan + stint_fuel clear must insert synthetic Auto pin over default_fuel=Push"
        );

        // 6b. `stint_fuel: null` + accept_save_plan under default_fuel=Push
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({ "default_fuel": { "mode": "push" } }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({
                "accept_save_plan": true,
                "stint_fuel": null
            }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "accept_save_plan + stint_fuel: null must insert synthetic Auto pin over default_fuel=Push"
        );

        // 6c. Future stint 2 Push + accept_save_plan on stint 1 under stale SavePct(3.9) & default_fuel=Push
        hard_tool.handle(json!({ "clear_all": true })).await.unwrap();
        hard_tool
            .handle(json!({
                "default_fuel": { "mode": "push" },
                "stint_fuel": [{ "stint": 1, "mode": "save_pct", "value": 3.9 }]
            }))
            .await
            .unwrap();
        hard_tool
            .handle(json!({
                "accept_save_plan": true,
                "stint_fuel": [{ "stint": 2, "mode": "push" }]
            }))
            .await
            .unwrap();
        let o_fut = engineer.orders();
        assert_eq!(
            o_fut.resolve_stint_target(1, false),
            StintFuelTarget::default(),
            "accept_save_plan + future stint 2 Push must unpin stint 1 to Auto: {o_fut:?}"
        );
        assert_eq!(
            o_fut.resolve_stint_target(2, false),
            StintFuelTarget::Push,
            "future stint 2 Push must be preserved: {o_fut:?}"
        );

        // 6d. Cancelling accept_save_plan alongside a future stint 2 entry must clean up stint 1 pin
        hard_tool
            .handle(json!({
                "accept_save_plan": false,
                "stint_fuel": [{ "stint": 2, "mode": "save_pct", "value": 5.0 }]
            }))
            .await
            .unwrap();
        assert_eq!(
            engineer.orders().resolve_stint_target(1, false),
            StintFuelTarget::Push,
            "cancelling accept_save_plan alongside future stint 2 entry must restore default_fuel=Push on stint 1"
        );
    }

    #[test]
    fn cancelling_a_save_bono_started_pins_push_on_the_current_stint() {
        let cancel = |mut orders: DriverStrategyOrders, auto_save_adopted: bool, input: Value| {
            let args: AdjustArgs = serde_json::from_value(input).unwrap();
            let ctx = LiveOrderContext {
                current_stint: 1,
                current_lap: 1,
                stint_start_lap: 1,
                lap_fraction: 0.0,
                live_damage: (0, false),
            };
            apply_args(&mut orders, ctx, false, auto_save_adopted, args).unwrap();
            orders
        };
        let off = json!({ "accept_save_plan": false });

        // Bono started the save itself, so there is no accepted plan to clear: pin Push.
        let orders = cancel(DriverStrategyOrders::default(), true, off.clone());
        assert_eq!(
            orders.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::Push))
        );

        // Nothing to cancel: leave the stint alone.
        let orders = cancel(DriverStrategyOrders::default(), false, off.clone());
        assert!(orders.stint_fuel.is_empty(), "{orders:?}");

        // The pilot accepted the plan: clearing the acceptance is enough.
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let orders = cancel(accepted, true, off);
        assert!(!orders.accept_save_plan);
        assert!(orders.stint_fuel.is_empty(), "{orders:?}");

        // An order for the final stint says nothing about this one, so the save still stops.
        let orders = cancel(
            DriverStrategyOrders::default(),
            true,
            json!({
                "accept_save_plan": false,
                "final_stint_fuel": { "mode": "save_pct", "value": 3.0 }
            }),
        );
        assert_eq!(orders.resolve_stint_target(1, false), StintFuelTarget::Push);

        // A race-wide target that does govern this stint is left to apply.
        let orders = cancel(
            DriverStrategyOrders::default(),
            true,
            json!({
                "accept_save_plan": false,
                "default_fuel": { "mode": "save_pct", "value": 3.0 }
            }),
        );
        assert_eq!(
            orders.resolve_stint_target(1, false),
            StintFuelTarget::SavePct(3.0)
        );

        // A target named in the same call wins over the implied Push.
        let orders = cancel(
            DriverStrategyOrders::default(),
            true,
            json!({
                "accept_save_plan": false,
                "stint_fuel": [{ "mode": "save_pct", "value": 2.0 }]
            }),
        );
        assert_eq!(
            orders.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::SavePct(2.0)))
        );
    }

    #[test]
    fn adjust_strategy_accepts_current_stint_phases_on_easy_and_hard_and_anchors_laps() {
        use crate::engineer::strategy::orders::{FuelPhase, PhaseBound};
        use crate::engineer::strategy::worker::LiveOrderContext;

        let apply_at = |lap: u32, frac: f64, input: Value| -> anyhow::Result<DriverStrategyOrders> {
            let args: AdjustArgs = serde_json::from_value(input)?;
            let mut orders = DriverStrategyOrders::default();
            let ctx = LiveOrderContext {
                current_stint: 1,
                current_lap: lap,
                stint_start_lap: 1,
                lap_fraction: frac,
                live_damage: (0, false),
            };
            apply_args(&mut orders, ctx, false, false, args)?;
            Ok(orders)
        };

        // Explicit until_lap on current stint is allowed by Easy guard
        let until_input = json!({
            "stint_fuel": [{
                "phases": [
                    { "mode": "save_pct", "value": 8.0, "until_lap": 20 },
                    { "mode": "push" }
                ]
            }]
        });
        assert!(easy_cant_adjust_strategy(&until_input).is_none());
        let o1 = apply_at(5, 0.2, until_input).unwrap();
        assert_eq!(
            o1.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(20)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ]))
        );

        // `laps: 3` anchored at lap 5: frac 0.2 -> anchor L5 -> UntilRaceLap(8); frac 0.8 -> anchor L6 -> UntilRaceLap(9)
        let laps_input = json!({
            "stint_fuel": [{
                "phases": [
                    { "mode": "push", "laps": 3 },
                    { "mode": "save_pct", "value": 6.0 }
                ]
            }]
        });
        let o_early = apply_at(5, 0.2, laps_input.clone()).unwrap();
        assert_eq!(
            o_early.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Phases(vec![
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: Some(PhaseBound::UntilRaceLap(8)),
                },
                FuelPhase {
                    target: StintFuelTarget::SavePct(6.0),
                    bound: None,
                },
            ]))
        );
        let o_late = apply_at(5, 0.8, laps_input).unwrap();
        assert_eq!(
            o_late.stint_fuel.get(&1),
            Some(&StintFuelSchedule::Phases(vec![
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: Some(PhaseBound::UntilRaceLap(9)),
                },
                FuelPhase {
                    target: StintFuelTarget::SavePct(6.0),
                    bound: None,
                },
            ]))
        );
    }

    #[test]
    fn adjust_strategy_accepts_future_stint_stint_laps_on_hard_and_rejects_until_lap_on_future_stints() {
        use crate::engineer::strategy::orders::{FuelPhase, PhaseBound};
        use crate::engineer::strategy::worker::LiveOrderContext;

        let ctx = LiveOrderContext {
            current_stint: 1,
            current_lap: 5,
            stint_start_lap: 1,
            lap_fraction: 0.2,
            live_damage: (0, false),
        };
        let fut_ok = json!({
            "stint_fuel": [{
                "stint": 2,
                "phases": [
                    { "mode": "save_pct", "value": 8.0, "laps": 15 },
                    { "mode": "push" }
                ]
            }]
        });
        assert!(easy_cant_adjust_strategy(&fut_ok).is_some(), "Easy must reject future stint");
        let args: AdjustArgs = serde_json::from_value(fut_ok).unwrap();
        let mut orders = DriverStrategyOrders::default();
        apply_args(&mut orders, ctx, false, false, args).unwrap();
        assert_eq!(
            orders.stint_fuel.get(&2),
            Some(&StintFuelSchedule::Phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::StintLaps(15)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ]))
        );

        // `until_lap` rejected on future stint, final_stint_fuel, and default_fuel
        for bad in [
            json!({ "stint_fuel": [{ "stint": 2, "phases": [{ "mode": "save_pct", "value": 8.0, "until_lap": 35 }, { "mode": "push" }] }] }),
            json!({ "final_stint_fuel": { "phases": [{ "mode": "save_pct", "value": 5.0, "until_lap": 40 }, { "mode": "push" }] } }),
            json!({ "default_fuel": { "phases": [{ "mode": "save_pct", "value": 5.0, "until_lap": 20 }, { "mode": "push" }] } }),
        ] {
            let parsed: Result<AdjustArgs, _> = serde_json::from_value(bad.clone());
            let mut o = DriverStrategyOrders::default();
            let res = parsed
                .map_err(|e| anyhow!("{e}"))
                .and_then(|a| apply_args(&mut o, ctx, false, false, a));
            assert!(res.is_err(), "future/final/default until_lap must fail: {bad}");
        }
    }

    #[test]
    fn adjust_strategy_rejects_invalid_phases() {
        use crate::engineer::strategy::worker::LiveOrderContext;

        let ctx = LiveOrderContext {
            current_stint: 1,
            current_lap: 10,
            stint_start_lap: 1,
            lap_fraction: 0.2,
            live_damage: (0, false),
        };
        for bad in [
            // auto inside phases
            json!({ "stint_fuel": [{ "phases": [{ "mode": "auto", "until_lap": 15 }, { "mode": "push" }] }] }),
            // clear inside phases
            json!({ "stint_fuel": [{ "phases": [{ "mode": "clear", "until_lap": 15 }, { "mode": "push" }] }] }),
            // empty phases
            json!({ "stint_fuel": [{ "phases": [] }] }),
            // > 4 phases
            json!({ "stint_fuel": [{ "phases": [
                { "mode": "push", "until_lap": 12 },
                { "mode": "save_pct", "value": 4.0, "until_lap": 14 },
                { "mode": "save_pct", "value": 6.0, "until_lap": 16 },
                { "mode": "save_pct", "value": 8.0, "until_lap": 18 },
                { "mode": "push" }
            ] }] }),
            // mixing mode + phases
            json!({ "stint_fuel": [{ "mode": "push", "phases": [{ "mode": "push" }] }] }),
            // non-monotonic until_lap
            json!({ "stint_fuel": [{ "phases": [
                { "mode": "save_pct", "value": 8.0, "until_lap": 20 },
                { "mode": "save_pct", "value": 4.0, "until_lap": 20 },
                { "mode": "push" }
            ] }] }),
            // already-elapsed until_lap <= current_lap (10)
            json!({ "stint_fuel": [{ "phases": [{ "mode": "save_pct", "value": 8.0, "until_lap": 10 }, { "mode": "push" }] }] }),
            // missing bound on non-final phase
            json!({ "stint_fuel": [{ "phases": [{ "mode": "save_pct", "value": 8.0 }, { "mode": "push" }] }] }),
            // bound on final phase
            json!({ "stint_fuel": [{ "phases": [{ "mode": "save_pct", "value": 8.0, "until_lap": 15 }, { "mode": "push", "until_lap": 20 }] }] }),
        ] {
            let parsed: Result<AdjustArgs, _> = serde_json::from_value(bad.clone());
            let mut o = DriverStrategyOrders::default();
            let res = parsed
                .map_err(|e| anyhow!("{e}"))
                .and_then(|a| apply_args(&mut o, ctx, false, false, a));
            assert!(res.is_err(), "invalid phases must be rejected: {bad}");
        }

        // Pre-lap-1 (`current_lap == 0`): `until_lap: 1` is dead-on-arrival and must be rejected.
        let lap0_ctx = LiveOrderContext {
            current_lap: 0,
            ..ctx
        };
        let dead_lap1: AdjustArgs = serde_json::from_value(json!({
            "stint_fuel": [{ "phases": [{ "mode": "save_pct", "value": 8.0, "until_lap": 1 }, { "mode": "push" }] }]
        }))
        .unwrap();
        let mut o0 = DriverStrategyOrders::default();
        assert!(
            apply_args(&mut o0, lap0_ctx, false, false, dead_lap1).is_err(),
            "until_lap: 1 on current_lap == 0 must be rejected"
        );
    }
}
