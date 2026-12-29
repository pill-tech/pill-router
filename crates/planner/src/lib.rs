//! pill-router planner: capacity calibration, demand forecasting, a multi-account
//! hourly simulator and the just-in-time banked-reset policy ([`jit`]).
//!
//! Entry point: [`plan`]. Spending is done by [`RedemptionExecutor`], which is
//! idempotent per grant; [`AutoConsumeScheduler`] ties planning, routing hints
//! and auto-consume together on an interval and when a pool runs dry.

pub mod calibration;
pub mod capacity;
pub mod demand;
pub mod executor;
#[cfg(feature = "fixture")]
pub mod fixture;
pub mod forecast;
pub mod jit;
pub mod lock_heals;
pub mod model_locks;
pub mod optimizer;
pub mod scheduler;
pub mod simulator;
pub mod types;

pub use calibration::{
    Calibration, CalibrationHistory, CalibrationSample, CalibrationSource, TierCalibration,
    WindowKind,
};
pub use capacity::{
    AccountCapacity, AccountState, FamilyCapacity, ModelGroupCapacity, NextUnlock,
    PoolCapacitySnapshot, ProviderCapacity, ScopedCapCapacity, StateCounts, compute_capacity,
    compute_capacity_with_demand, compute_capacity_with_priorities, in_antigravity_lane,
};
pub use demand::{
    DemandProfile, FamilyShares, MAX_DEMAND_MULTIPLIER, MAX_HORIZON_DAYS, MIN_DEMAND_MULTIPLIER,
    StreamKey, clamp_horizon_days, observed_burn_usd_per_hour, quota_observed_rates,
    quota_observed_rates_with_history,
};
pub use executor::{
    LastTry, LedgerHolds, RecentSpend, RedemptionExecutor, ledger_holds, recently_refused_grants,
};
pub use forecast::{
    AccountSwimlane, ApiProviderSpend, DetailedForecast, ForecastEventKind, ForecastOptions,
    ForecastUnlock, ForecastWhatIf, HourOutcome, HourPoint, LaneState, PaidApiForecast,
    ResetPreview, SwimlaneEvent, SwimlaneSegment, WasteRisk, WhatIfDelta, build_detailed_forecast,
    build_detailed_forecast_from_run, hour_outcome, preview_reset_grant,
};
pub use jit::{JitPolicy, JitRedemption};
pub use lock_heals::expected_lock_ends;
pub use model_locks::{
    LOCKOUT_DEMAND_COVERAGE, ModelLockout, demanded_model_weights, model_lockouts,
};
pub use optimizer::{
    PlanRun, auto_due, build_world, evaluate_schedule, lane_display_name, plan, plan_run,
    provider_name, runway_parts,
};
pub use scheduler::{
    AutoConsumeScheduler, CALIBRATION_RETENTION_DAYS, JIT_CHECK_MAX_INTERVAL_SECS,
    META_CALIBRATION_SAMPLES, NUDGE_MIN_GAP_SECS, PlannerInputSource, ResetEnded, ResetTurn,
    SchedulerRun, SharedCalibration,
};
pub use types::*;
