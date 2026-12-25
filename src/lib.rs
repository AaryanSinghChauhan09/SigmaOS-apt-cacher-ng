//! SigmaOS-apt-cacher-ng — pull-through APT package cache daemon.
//!
//! Caches Debian repository objects (`.deb`, indices, `InRelease`)
//! on local disk with ETag/Last-Modified revalidation, host allow
//! lists, and remap rules. HTTP transport lives in [`proxy`]; config
//! in [`config`]; storage in [`cache`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cache;
pub mod config;
pub mod proxy;

pub use cache::{parse_remote_url, Cache, CacheError, Entry, Meta, RemoteKey, StoreAttrs};
pub use config::{load_config, parse_config, parse_duration, Config, ConfigError};
pub use proxy::{
    handle_connection, parse_request, serve, Body, Fetched, Fetcher, Proxy, Request, Response,
};

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
