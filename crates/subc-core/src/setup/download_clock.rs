use chrono::{DateTime, FixedOffset, Local};
use cortexkit_causes::{Cause, Value};

use crate::causes::{self, setup::CLOCK_WRONG};

const START: &str = "This computer's clock may be wrong. It says ";
const END: &str = ". Set the clock, then try again.";
const STAMP: &str = "%Y-%m-%d %H:%M:%S %:z";

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ClockWrong(DateTime<FixedOffset>);

impl ClockWrong {
    fn now() -> Self {
        Self(Local::now().fixed_offset())
    }

    pub(super) fn from_downloader(detail: &str) -> Option<Self> {
        let detail = detail.to_ascii_lowercase();
        [
            // curl's TLS backends report either a sentence or a platform code.
            "certificate is not yet valid",
            "certificate is not yet active",
            "certificate has expired",
            "certificate is expired",
            "certificate expired",
            "cssmerr_tp_cert_expired",
            "cssmerr_tp_cert_not_valid_yet",
            // Windows can describe either end of the validity period with one error.
            "a required certificate is not within its validity period",
            "certificate is not within its validity period",
            "nottimevalid",
            "cert_e_expired",
            "sec_e_cert_expired",
            "0x800b0101",
            "0x80090328",
        ]
        .iter()
        .any(|words| detail.contains(words))
        .then(Self::now)
    }

    pub(super) fn from_client(error: &ureq::Error) -> Option<Self> {
        use rustls::CertificateError as Cert;
        matches!(
            super::internet::rustls_error(error),
            Some(rustls::Error::InvalidCertificate(
                Cert::Expired
                    | Cert::ExpiredContext { .. }
                    | Cert::NotValidYet
                    | Cert::NotValidYetContext { .. }
            ))
        )
        .then(Self::now)
    }

    /// Setup's transaction errors carry text. Recover the local timestamp from
    /// the sentence we wrote, not from the transport error or an HTTP header.
    pub(super) fn from_sentence(detail: &str) -> Option<Self> {
        let (_, after) = detail.split_once(START)?;
        let (stamp, _) = after.split_once(END)?;
        DateTime::parse_from_str(stamp, STAMP).ok().map(Self)
    }

    pub(super) fn sentence(&self) -> String {
        format!("{START}{}{END}", self.0.format(STAMP))
    }

    pub(super) fn cause(&self) -> Cause {
        let cause = causes::new(CLOCK_WRONG);
        match u64::try_from(self.0.timestamp_millis()) {
            Ok(at) => cause.with_value("at", Value::time(at)),
            Err(_) => cause,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_failure_uses_the_local_time_for_curl_and_windows_not_the_server_date() {
        for raw in [
            "curl: (60) SSL certificate problem: certificate is not yet valid",
            "curl: (60) SSL certificate problem: certificate has expired",
            "curl: (60) SSL certificate problem: CSSMERR_TP_CERT_EXPIRED",
            "Invoke-WebRequest: A required certificate is not within its validity period when verifying against the current system clock or the timestamp in the signed file.",
            "GetResponse: The remote certificate is invalid because of errors in the certificate chain: NotTimeValid",
            "schannel: SEC_E_CERT_EXPIRED (0x80090328)",
        ] {
            let before = Local::now().timestamp();
            let detail = format!("{raw}\nDate: Sat, 01 Jan 2000 01:02:03 GMT");
            let clock = ClockWrong::from_downloader(&detail).unwrap();
            let sentence = clock.sentence();
            assert!(sentence.starts_with("This computer's clock may be wrong. It says "));
            assert!(sentence.ends_with(". Set the clock, then try again."));
            assert!(!sentence.contains(raw) && !sentence.contains("Sat, 01 Jan 2000"));
            let shown = ClockWrong::from_sentence(&sentence).unwrap().0;
            assert!((before..=Local::now().timestamp()).contains(&shown.timestamp()));
            assert_eq!(shown.offset(), Local::now().fixed_offset().offset());
        }
    }

    #[test]
    fn clock_failure_does_not_claim_other_certificate_or_transport_errors() {
        for raw in [
            "curl: (60) SSL certificate problem: unable to get local issuer certificate",
            "curl: (60) SSL: no alternative certificate subject name matches target hostname",
            "curl: (60) SSL certificate problem: certificate revoked",
            "The remote certificate is invalid according to the validation procedure.",
            "The underlying connection was closed: Could not establish trust relationship for the SSL/TLS secure channel.",
            "GetResponse: RemoteCertificateNameMismatch, UntrustedRoot",
            "curl: (56) Recv failure",
        ] {
            assert!(ClockWrong::from_downloader(raw).is_none(), "{raw}");
        }
    }
}
