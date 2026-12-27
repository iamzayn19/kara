//! Shared foundations for Kara: configuration, filesystem layout, the
//! permission policy, privacy reporting and structured task state.

pub mod config;
pub mod config_edit;
pub mod paths;
pub mod permissions;
pub mod privacy;
pub mod state;

pub use config::Config;
pub use paths::KaraPaths;
pub use permissions::{Mode, PermissionPolicy, PolicyDecision};

/// Version of the Kara binary and crates.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Project identity used in user-facing output.
pub const REPOSITORY_URL: &str = "https://github.com/iamzayn19/kara";

/// The current UTC time as RFC 3339, always with six fractional digits so
/// stored timestamps sort as text.
pub fn now_rfc3339() -> String {
    rfc3339(time::OffsetDateTime::now_utc())
}

fn rfc3339(t: time::OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.microsecond()
    )
}

#[cfg(test)]
mod time_tests {
    #[test]
    fn timestamps_are_zero_padded_utc() {
        let t = time::OffsetDateTime::from_unix_timestamp_nanos(1_767_323_045_000_042_000).unwrap();
        assert_eq!(super::rfc3339(t), "2026-01-02T03:04:05.000042+00:00");
    }
}
