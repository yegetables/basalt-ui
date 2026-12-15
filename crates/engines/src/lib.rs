//! Inference engine contract, first-class Basalt adapter, and non-blocking process supervisor.

pub mod app_updater;
pub mod basalt;
pub mod basalt_config;
pub mod contract;
pub mod doctor;
pub mod engine_metrics;
pub mod gpu_plan;
pub mod python_env;
pub mod raw_args;
pub mod release_manifest;
pub mod supervisor;
pub mod toolchain;
pub mod updater;
