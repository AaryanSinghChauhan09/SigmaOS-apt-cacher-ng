//! acgn-style configuration parsing (`apt-cacher-ng` flavored).
//!
//! Line-oriented `key value` config with `#` comments. Unknown keys are
//! collected as warnings, never fatal — matching the tolerant posture of
//! the reference daemon's config loader.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Default listen address/port.
pub const DEFAULT_BIND: &str = "0.0.0.0";
/// Default listen port (apt-cacher-ng default is 3142).
pub const DEFAULT_PORT: u16 = 3142;
/// Default cache root.
pub const DEFAULT_CACHE_DIR: &str = "/var/cache/apt-cacher-ng";

/// Parsed daemon configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Interface address to bind (`0.0.0.0` = all).
    pub bind_address: String,
    /// TCP port.
    pub port: u16,
    /// Cache root directory.
    pub cache_dir: PathBuf,
    /// Seconds a cached object stays fresh without revalidation.
    pub max_age_secs: u64,
    /// Free-space floor in MiB below which the cache refuses new writes.
    pub min_free_mib: u64,
    /// Whether to follow/remap `http://` requests to `https://` upstream.
    pub allow_user_ports: bool,
    /// Hostnames allowed to be fetched (empty = any).
    pub allowed_hosts: Vec<String>,
    /// Upstream base override for testing/private mirrors
    /// (`host -> base url`).
    pub remap: BTreeMap<String, String>,
    /// Debug logging.
    pub debug: bool,
    /// Parse warnings (unknown keys etc.).
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_address: DEFAULT_BIND.to_string(),
            port: DEFAULT_PORT,
            cache_dir: PathBuf::from(DEFAULT_CACHE_DIR),
            max_age_secs: 24 * 3600,
            min_free_mib: 512,
            allow_user_ports: false,
            allowed_hosts: Vec::new(),
            remap: BTreeMap::new(),
            debug: false,
            warnings: Vec::new(),
        }
    }
}

/// Errors loading configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// File could not be read.
    #[error("cannot read config {path}: {source}")]
    Io {
        /// Path.
        path: PathBuf,
        /// Source error.
        source: std::io::Error,
    },
    /// A known key had an invalid value.
    #[error("invalid value for '{key}': {reason}")]
    Invalid {
        /// Config key.
        key: &'static str,
        /// Why it failed.
        reason: String,
    },
}

fn parse_kv(line: &str) -> Option<(&str, &str)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return None;
    }
    let mut it = t.splitn(2, char::is_whitespace);
    let k = it.next()?;
    let v = it.next().unwrap_or("").trim();
    Some((k, v))
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parse config text into [`Config`] (starting from defaults).
pub fn parse_config(text: &str) -> Result<Config, ConfigError> {
    let mut cfg = Config::default();
    for raw in text.lines() {
        let Some((key, val)) = parse_kv(raw) else {
            continue;
        };
        match key {
            "BindAddress" => cfg.bind_address = val.to_string(),
            "Port" | "ListenPort" => {
                cfg.port = val.parse::<u16>().map_err(|_| ConfigError::Invalid {
                    key: "Port",
                    reason: format!("'{val}' is not a valid port"),
                })?;
            }
            "CacheDir" => cfg.cache_dir = PathBuf::from(val),
            "MaxAge" | "ExThreshold" => {
                // Accept seconds or "Nd"/"Nh" suffixes.
                cfg.max_age_secs = parse_duration(val).ok_or_else(|| ConfigError::Invalid {
                    key: "MaxAge",
                    reason: format!("cannot parse duration '{val}'"),
                })?;
            }
            "MinFreeMib" | "MinFreeSpace" => {
                cfg.min_free_mib =
                    val.trim_end_matches("M")
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| ConfigError::Invalid {
                            key: "MinFreeMib",
                            reason: format!("'{val}' is not a MiB count"),
                        })?;
            }
            "AllowUserPorts" => {
                cfg.allow_user_ports = parse_bool(val).unwrap_or(false);
            }
            "AllowedHosts" | "AllowUser" => {
                cfg.allowed_hosts = val
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "Remap" => {
                // `Remap <host> <base-url-prefix>`
                let mut it = val.split_whitespace();
                if let (Some(h), Some(base)) = (it.next(), it.next()) {
                    cfg.remap
                        .insert(h.to_string(), base.trim_end_matches('/').to_string());
                } else {
                    cfg.warnings.push(format!("malformed Remap line: '{raw}'"));
                }
            }
            "Debug" => cfg.debug = parse_bool(val).unwrap_or(false),
            _ => cfg
                .warnings
                .push(format!("unknown config key '{key}' ignored")),
        }
    }
    Ok(cfg)
}

/// Load `<path>`; missing file yields defaults + warning-free config.
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => parse_config(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Parse `3600`, `90m`, `24h`, `7d` into seconds.
pub fn parse_duration(v: &str) -> Option<u64> {
    let v = v.trim();
    let (num, mult) = if let Some(n) = v.strip_suffix('d') {
        (n, 86_400)
    } else if let Some(n) = v.strip_suffix('h') {
        (n, 3_600)
    } else if let Some(n) = v.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = v.strip_suffix('s') {
        (n, 1)
    } else {
        (v, 1)
    };
    num.trim().parse::<u64>().ok().map(|n| n * mult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_full_config() {
        // Arrange
        let text = "# comment\nBindAddress 127.0.0.1\nPort 8080\nCacheDir /tmp/c\nMaxAge 2h\nAllowedHosts deb.debian.org,security.debian.org\nRemap deb.debian.org http://mirror.local/debian\nDebug true\nBogus key here\n";
        // Act
        let c = parse_config(text).unwrap();
        // Assert
        assert_eq!(c.bind_address, "127.0.0.1");
        assert_eq!(c.port, 8080);
        assert_eq!(c.cache_dir, PathBuf::from("/tmp/c"));
        assert_eq!(c.max_age_secs, 7200);
        assert_eq!(c.allowed_hosts.len(), 2);
        assert_eq!(
            c.remap.get("deb.debian.org").map(String::as_str),
            Some("http://mirror.local/debian")
        );
        assert!(c.debug);
        assert!(c.warnings.iter().any(|w| w.contains("Bogus")));
    }

    #[test]
    fn missing_file_gives_defaults() {
        // Arrange
        let p = PathBuf::from("/nonexistent/acng.conf");
        // Act
        let c = load_config(&p).unwrap();
        // Assert
        assert_eq!(c.port, DEFAULT_PORT);
        assert_eq!(c.cache_dir, PathBuf::from(DEFAULT_CACHE_DIR));
    }

    #[test]
    fn invalid_port_is_error() {
        // Arrange
        let text = "Port notaport\n";
        // Act
        let r = parse_config(text);
        // Assert
        assert!(matches!(r, Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn duration_suffixes() {
        // Arrange / Act / Assert
        assert_eq!(parse_duration("3600"), Some(3600));
        assert_eq!(parse_duration("90m"), Some(5400));
        assert_eq!(parse_duration("24h"), Some(86400));
        assert_eq!(parse_duration("7d"), Some(604800));
        assert_eq!(parse_duration("bogus"), None);
    }
}
