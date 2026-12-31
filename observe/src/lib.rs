#![forbid(unsafe_code)]
pub mod bundle;
mod counts;
pub mod flight;
pub mod logger;
pub mod panic;
pub mod paths;
pub mod redact;
pub mod zip_store;

pub fn id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:016x}{:04x}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64
            ^ u64::from(std::process::id()),
        NEXT.fetch_add(1, Ordering::Relaxed) as u16
    )
}
pub fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub use log::Level;
