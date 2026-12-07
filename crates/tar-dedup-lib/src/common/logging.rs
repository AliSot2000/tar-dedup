use crate::error::Result;
use std::time::Instant;

pub fn handle_integrity_result(
    result: &Result<()>, total: u64, started: Instant, phase: &str) -> () {
    match &result {
        Ok(()) => tracing::info!(
            "integrity checks after `{}` done: {total} checks in {}",
            phase,
            crate::common::formatting::format_elapsed(started.elapsed()),
        ),
        Err(e) => tracing::warn!(
            "integrity checks after `{}` stopped: {e}",
            phase,
        ),
    }
}