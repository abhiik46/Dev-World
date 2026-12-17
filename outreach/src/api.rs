//! Shared boundaries for credentials and HTTPS. Keep secrets out of diagnostics.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::de::DeserializeOwned;
use std::{env, time::Duration};

pub fn setting(name: &str, default: Option<&str>) -> Result<String> {
    let value = match env::var(name) {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => default.with_context(|| format!("set {name}"))?.into(),
        Err(_) => bail!("{name} must be valid UTF-8"),
    };
    ensure!(
        !value.trim().is_empty() && !value.contains(char::is_control),
        "empty or invalid {name}"
    );
    Ok(value)
}

pub fn client(seconds: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(seconds)))
        .https_only(true)
        .max_redirects(0)
        .build()
        .into()
}

pub fn read<T: DeserializeOwned>(
    provider: &str,
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<T> {
    // Transport errors and provider bodies may contain credentials or private copy.
    let mut response = response.map_err(|error| match error {
        ureq::Error::StatusCode(code) => {
            let hint = match code {
                401 | 403 => "check credentials and permissions",
                429 => "rate limit or quota reached",
                500..=599 => "provider unavailable",
                _ => "check request settings",
            };
            anyhow!("{provider} returned HTTP {code} ({hint})")
        }
        ureq::Error::Timeout(_) => anyhow!("{provider} request timed out"),
        _ => anyhow!("{provider} request failed. Check connectivity and TLS"),
    })?;
    ensure!(
        response.status().is_success(),
        "unexpected {provider} status"
    );
    response
        .body_mut()
        .with_config()
        .limit(128 * 1024)
        .read_json()
        .map_err(|_| anyhow!("invalid {provider} response"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use ureq::{Body, Error, http::Response};

    #[test]
    fn errors_include_safe_hints_without_credentials_or_provider_content() {
        let error = read::<Value>("API", Err(Error::StatusCode(429))).unwrap_err();
        assert!(error.to_string().contains("quota"));

        let secret = "DO-NOT-LOG";
        let cases = [
            Err(Error::BadUri(secret.into())),
            Ok(Response::new(Body::builder().data(secret))),
            Ok(Response::builder()
                .status(307)
                .body(Body::builder().data(secret))
                .unwrap()),
        ];
        for case in cases {
            let error = read::<Value>("API", case).unwrap_err();
            assert!(!format!("{error:?}").contains(secret));
        }
    }

    #[test]
    fn oversized_json_is_rejected() {
        let body = Body::builder().data(format!("\"{}\"", "a".repeat(128 * 1024)));
        assert!(read::<Value>("API", Ok(Response::new(body))).is_err());
    }
}
