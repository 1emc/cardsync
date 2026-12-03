use std::{env, fmt, net::SocketAddr, time::Duration};
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub fn expose_secret(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    // Read from PUBLIC_BASE_URL; reserved for absolute-URL generation (e.g. MDM
    // profiles). Not consumed yet, so silence the dead-code lint for now.
    #[allow(dead_code)]
    pub public_base_url: String,
    pub database_url: String,
    pub admin_api_token: SecretString,
    pub suppression_secret: SecretString,
    pub microsoft_tenant_id: Option<String>,
    pub microsoft_client_id: Option<String>,
    pub microsoft_client_secret: Option<SecretString>,
    /// Interval of the background sync (`SYNC_INTERVAL_MINUTES`); `None` = off.
    pub sync_interval: Option<Duration>,
}

/// Smallest accepted `SYNC_INTERVAL_MINUTES` (protects Microsoft Graph quotas).
pub const MIN_SYNC_INTERVAL_MINUTES: u64 = 5;
/// Largest accepted `SYNC_INTERVAL_MINUTES` (one week).
pub const MAX_SYNC_INTERVAL_MINUTES: u64 = 7 * 24 * 60;

/// Parses `SYNC_INTERVAL_MINUTES`: unset, empty or `0` disables scheduled sync.
pub fn parse_sync_interval(raw: Option<&str>) -> anyhow::Result<Option<Duration>> {
    let raw = raw.map(str::trim).unwrap_or_default();
    if raw.is_empty() {
        return Ok(None);
    }
    let minutes: u64 = raw.parse().map_err(|_| {
        anyhow::anyhow!("SYNC_INTERVAL_MINUTES must be a whole number of minutes (0 = disabled)")
    })?;
    match minutes {
        0 => Ok(None),
        MIN_SYNC_INTERVAL_MINUTES..=MAX_SYNC_INTERVAL_MINUTES => {
            Ok(Some(Duration::from_secs(minutes * 60)))
        }
        _ => anyhow::bail!(
            "SYNC_INTERVAL_MINUTES must be 0 (disabled) or between {MIN_SYNC_INTERVAL_MINUTES} and {MAX_SYNC_INTERVAL_MINUTES}"
        ),
    }
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        match dotenvy::dotenv() {
            Ok(_) => {}
            Err(dotenvy::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let admin_api_token = required_secret("ADMIN_API_TOKEN", 32)?;
        let suppression_secret = required_secret("SUPPRESSION_SECRET", 32)?;

        Ok(Self {
            bind_addr: env::var("BIND_ADDR")
                .unwrap_or_else(|_| "127.0.0.1:3000".into())
                .parse()?,
            public_base_url: env::var("PUBLIC_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:3000".into()),
            database_url: required_non_empty("DATABASE_URL")?,
            admin_api_token,
            suppression_secret,
            microsoft_tenant_id: env::var("MICROSOFT_TENANT_ID")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            microsoft_client_id: env::var("MICROSOFT_CLIENT_ID")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            microsoft_client_secret: env::var("MICROSOFT_CLIENT_SECRET")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(SecretString::new),
            sync_interval: parse_sync_interval(env::var("SYNC_INTERVAL_MINUTES").ok().as_deref())?,
        })
    }

    /// `true` if all Microsoft Graph credentials are set.
    pub fn microsoft_credentials_configured(&self) -> bool {
        self.microsoft_tenant_id.is_some()
            && self.microsoft_client_id.is_some()
            && self.microsoft_client_secret.is_some()
    }
}

fn required_non_empty(name: &str) -> anyhow::Result<String> {
    let value = env::var(name)?;
    if value.trim().is_empty() {
        anyhow::bail!("{name} must not be empty");
    }
    Ok(value)
}

fn required_secret(name: &str, min_len: usize) -> anyhow::Result<SecretString> {
    let value = required_non_empty(name)?;
    if value.len() < min_len {
        anyhow::bail!("{name} must be at least {min_len} bytes long");
    }
    Ok(SecretString::new(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_interval_disabled_by_default() {
        for raw in [None, Some(""), Some("  "), Some("0")] {
            assert!(matches!(parse_sync_interval(raw), Ok(None)), "{raw:?}");
        }
    }

    #[test]
    fn sync_interval_in_minutes() {
        assert!(matches!(
            parse_sync_interval(Some(" 15 ")),
            Ok(Some(d)) if d.as_secs() == 15 * 60
        ));
        assert!(matches!(
            parse_sync_interval(Some("5")),
            Ok(Some(d)) if d.as_secs() == 5 * 60
        ));
    }

    #[test]
    fn sync_interval_rejects_too_small_too_large_and_garbage() {
        for raw in ["1", "4", "10081", "-5", "1.5", "15m", "abc"] {
            assert!(parse_sync_interval(Some(raw)).is_err(), "{raw}");
        }
    }
}
