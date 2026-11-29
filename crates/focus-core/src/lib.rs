#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests may unwrap"))]

mod cgroup;
mod rules;

pub use cgroup::{Unit, current_uid, parse_cgroup, unit_for_pid};
pub use rules::{
    Config, ConfigError, DEFAULT_WEIGHT, MAX_FILE_BYTES, Rule, config_path, load_config,
};
