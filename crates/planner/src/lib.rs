//! pill-router planner: capacity calibration, demand forecasting, a multi-account
//! hourly simulator and the horizon beam-search banked-reset optimizer.
//!
//! Entry point: [`plan`]. Spending is done by [`RedemptionExecutor`], which is
//! idempotent per grant; [`AutoConsumeScheduler`] ties planning, routing hints
//! and auto-consume together on an interval.

pub mod calibration;
pub mod demand;
pub mod executor;
pub mod optimizer;
pub mod scheduler;
pub mod simulator;
pub mod types;

pub use calibration::{
    Calibration, CalibrationHistory, CalibrationSample, CalibrationSource, TierCalibration,
    WindowKind,
};
pub use demand::{
    DemandProfile, StreamKey, observed_burn_usd_per_hour, quota_observed_rates,
    quota_observed_rates_with_history,
};
pub use executor::RedemptionExecutor;
pub use optimizer::{auto_due, build_world, evaluate_schedule, plan, provider_name, runway_parts};
pub use scheduler::{AutoConsumeScheduler, PlannerInputSource, SchedulerRun, SharedCalibration};
pub use types::*;
