use std::time::Duration;

/// How long to wait after "too many requests" when Riot doesn't say.
const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(10);
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(120);

pub fn rate_limit_wait(retry_after: Option<&str>) -> Duration {
    retry_after
        .and_then(|seconds| seconds.trim().parse().ok())
        .map_or(DEFAULT_RATE_LIMIT_WAIT, Duration::from_secs)
        .clamp(Duration::from_secs(1), MAX_RATE_LIMIT_WAIT)
}

#[cfg(test)]
mod tests {
    use super::rate_limit_wait;

    #[test]
    fn waits_as_long_as_riot_asks_within_limits() {
        assert_eq!(rate_limit_wait(Some("37")).as_secs(), 37);
        assert_eq!(rate_limit_wait(Some("0")).as_secs(), 1);
        assert_eq!(rate_limit_wait(Some("86400")).as_secs(), 120);
        assert_eq!(rate_limit_wait(Some("soon")).as_secs(), 10);
        assert_eq!(rate_limit_wait(None).as_secs(), 10);
    }
}
