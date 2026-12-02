use std::env;
use std::fmt;
use std::time::Duration;

use crate::transport::RetryPolicy;

#[derive(Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Origin agents reach this server at, used to build attachment upload URLs.
    pub public_url: Option<String>,
    pub max_upload_bytes: usize,
    /// How upstream 429s and transient failures are retried.
    pub retry: RetryPolicy,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("public_url", &self.public_url)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .field("retry", &self.retry)
            .finish()
    }
}

impl ServerConfig {
    pub fn from_env() -> Self {
        let mut cfg = from_env_values(
            env::var("MCP_HOST").ok(),
            env::var("MCP_PORT").ok(),
            env::var("MCP_PUBLIC_URL").ok(),
            env::var("MCP_MAX_UPLOAD_BYTES").ok(),
        );
        cfg.retry = retry_from_env_values(
            env::var("MCP_RETRY_MAX_ATTEMPTS").ok(),
            env::var("MCP_RETRY_MAX_WAIT_SECONDS").ok(),
            env::var("MCP_RETRY_BUDGET_SECONDS").ok(),
        );
        cfg
    }
}

/// Unset or unreadable values keep their default; attempts are held to 1..=10, a wait to 1..=300 s, the budget to 1..=600 s.
fn retry_from_env_values(
    max_attempts: Option<String>,
    max_wait_seconds: Option<String>,
    budget_seconds: Option<String>,
) -> RetryPolicy {
    let defaults = RetryPolicy::default();
    let seconds = |value: Option<String>, default: Duration, longest: u64| {
        value
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|n| Duration::from_secs(n.clamp(1, longest)))
            .unwrap_or(default)
    };
    RetryPolicy {
        max_attempts: max_attempts
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map(|n| n.clamp(1, 10))
            .unwrap_or(defaults.max_attempts),
        max_wait: seconds(max_wait_seconds, defaults.max_wait, 300),
        budget: seconds(budget_seconds, defaults.budget, 600),
    }
}

fn from_env_values(
    host: Option<String>,
    port: Option<String>,
    public_url: Option<String>,
    max_upload: Option<String>,
) -> ServerConfig {
    ServerConfig {
        host: host.unwrap_or_else(|| "0.0.0.0".into()),
        port: port.as_deref().and_then(|p| p.parse().ok()).unwrap_or(8432),
        public_url: public_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty()),
        max_upload_bytes: max_upload
            .as_deref()
            .and_then(|p| p.parse().ok())
            .unwrap_or(crate::upload::DEFAULT_MAX_UPLOAD_BYTES),
        retry: RetryPolicy::default(),
    }
}

#[cfg(test)]
fn from_host_port(host: Option<String>, port: Option<String>) -> ServerConfig {
    from_env_values(host, port, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_vars_missing() {
        let c = from_host_port(None, None);
        assert_eq!(c.host, "0.0.0.0");
        assert_eq!(c.port, 8432);
    }

    #[test]
    fn parses_host_and_port() {
        let c = from_host_port(Some("127.0.0.1".into()), Some("9000".into()));
        assert_eq!(c.host, "127.0.0.1");
        assert_eq!(c.port, 9000);
    }

    #[test]
    fn invalid_port_falls_back_to_default() {
        let c = from_host_port(None, Some("not-a-port".into()));
        assert_eq!(c.port, 8432);
    }

    #[test]
    fn upload_settings() {
        let c = from_env_values(
            None,
            None,
            Some(" https://mcp.example.com ".into()),
            Some("1024".into()),
        );
        assert_eq!(c.public_url.as_deref(), Some("https://mcp.example.com"));
        assert_eq!(c.max_upload_bytes, 1024);
        let d = from_env_values(None, None, Some("".into()), Some("nope".into()));
        assert!(d.public_url.is_none());
        assert_eq!(d.max_upload_bytes, crate::upload::DEFAULT_MAX_UPLOAD_BYTES);
    }

    #[test]
    fn retry_defaults_when_vars_missing_or_unreadable() {
        assert_eq!(
            retry_from_env_values(None, None, None),
            RetryPolicy::default()
        );
        assert_eq!(
            retry_from_env_values(Some("many".into()), Some("-3".into()), Some("".into())),
            RetryPolicy::default()
        );
        assert_eq!(from_host_port(None, None).retry, RetryPolicy::default());
    }

    #[test]
    fn retry_settings_are_read_and_attempts_are_bounded() {
        let p = retry_from_env_values(Some(" 6 ".into()), Some("5".into()), Some("12".into()));
        assert_eq!(
            p,
            RetryPolicy {
                max_attempts: 6,
                max_wait: Duration::from_secs(5),
                budget: Duration::from_secs(12),
            }
        );
        assert_eq!(
            retry_from_env_values(Some("0".into()), None, None).max_attempts,
            1
        );
        assert_eq!(
            retry_from_env_values(Some("500".into()), None, None).max_attempts,
            10
        );
        let low = retry_from_env_values(None, Some("0".into()), Some("0".into()));
        assert_eq!(low.max_wait, Duration::from_secs(1));
        assert_eq!(low.budget, Duration::from_secs(1));
        let high = u64::MAX.to_string();
        let high = retry_from_env_values(None, Some(high.clone()), Some(high));
        assert_eq!(high.max_wait, Duration::from_secs(300));
        assert_eq!(high.budget, Duration::from_secs(600));
    }
}
