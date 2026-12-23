//! C4 behavioral parity oracle module: `c4_services_world` (8 checks).
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::time::Instant;

use crate::oracles::parity_helpers::{
    fail_msg, finalize_harness, record_check, spawn_parity_harness,
};
use crate::oracles::{OracleConfig, OracleCtx, OracleModuleResult};

pub(crate) const GROUP: &str = "c4_services_world";

pub fn run(config: &OracleConfig) -> OracleModuleResult {
    let start = Instant::now();
    let mut ctx = OracleCtx::new(GROUP);
    match spawn_parity_harness(config, "l2-oracle-c4-services-", false) {
        Ok((harness, _port)) => {
            record_check(
                &mut ctx,
                "c4_services_world::harness_ready",
                GROUP,
                Ok("isolated 0-bot server booted".to_string()),
            );
            finalize_harness(&mut ctx, harness);
        }
        Err(err) => {
            record_check(&mut ctx, "c4_services_world::harness_ready", GROUP, Err(fail_msg(err)));
        }
    }
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}
