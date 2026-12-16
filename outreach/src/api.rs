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
        .max_redirects(0)
        .build()
        .into()
}

pub fn read<T: DeserializeOwned>(
    provider: &str,
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<T> {
    let mut response = response.map_err(|error| match error {
        ureq::Error::StatusCode(code) => anyhow!("{provider} returned HTTP {code}"),
        _ => anyhow!("{provider} request failed"),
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
