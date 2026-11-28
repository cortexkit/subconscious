use std::time::Duration;

/// Reserve time for the daemon to queue and deliver an operator prompt and
/// recover its provider. Even older daemons and log mode get the same budget:
/// the wire does not advertise whether a privileged request will prompt.
pub(super) fn operator() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(millis) = std::env::var_os("CK_TEST_OPERATOR_RESPONSE_BUDGET_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(millis);
    }
    super::OPERATOR_RESPONSE_BUDGET
}

/// Two seconds is the production deadline for a domain's `--ck-domain` probe;
/// it is what keeps a wedged domain binary from holding `ck --help` hostage.
/// Test builds may widen it, because the CLI suite proves discovery with
/// shell-script domains on a host that is also running eight hundred other
/// tests, where a script's own startup has exceeded two seconds and a genuine
/// domain then read as refused.
pub(super) fn domain_probe() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(millis) = std::env::var_os("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(millis);
    }
    super::DOMAIN_PROBE_TIMEOUT
}

/// Two seconds is the production deadline for the bare `ck` dashboard's daemon
/// probe: a wedged daemon must not hold the screen. Test builds may widen it,
/// because on a loaded 2-vCPU CI runner a healthy test daemon has taken longer
/// than two seconds to answer, and the dashboard then rendered it as stopped.
pub(super) fn dashboard_probe() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(millis) = std::env::var_os("CK_TEST_DASHBOARD_PROBE_TIMEOUT_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(millis);
    }
    super::DASHBOARD_PROBE_TIMEOUT
}
