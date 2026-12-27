use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Keep subsecond precision so a timeout cannot outlive its Unix deadline
/// by rounding the current time down to whole seconds.
pub(crate) fn until_unix_seconds(deadline: u32) -> Duration {
    let expiry = UNIX_EPOCH + Duration::from_secs(deadline.into());
    expiry.duration_since(SystemTime::now()).unwrap_or_default()
}
