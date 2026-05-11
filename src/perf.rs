use chrono::{DateTime, Utc};
use std::time::Instant;

pub fn elapsed_ms(started_at: Instant) -> u64 {
    started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

pub fn since_ms(started_at: DateTime<Utc>) -> i64 {
    Utc::now()
        .signed_duration_since(started_at)
        .num_milliseconds()
        .max(0)
}
