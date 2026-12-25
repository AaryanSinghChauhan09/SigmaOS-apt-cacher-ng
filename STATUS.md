# SigmaOS-apt-cacher-ng — Status, Connections & AI Agent Rules

> **Last Inspected:** 2026-12-25 · **License:** `GPL-3.0-or-later` · **Maturity:** `Beta`

## 1. Current Working Status

- **Description:** APT package-cache daemon — pull-through proxy for Debian repositories with local .deb cache, IPv6/IPv4 listener, noninteractive config
- **Category / Domain:** `system` (Package Management & Distro Parity)
- **Primary Language:** `Rust` · **Source Files:** 5 (1524 non-empty LOC) · **Dedicated Test Files:** 1
- **Rust Safety Guard (`#![forbid(unsafe_code)]`):** Yes
- **Implemented:** `src/config.rs` (acng-style `key value` config — BindAddress/Port/CacheDir/MaxAge durations/MinFreeMib/AllowUserPorts/AllowedHosts/Remap/Debug, tolerant unknown-key warnings) + `src/cache.rs` (`<scheme>_<host>[:port]/<path>` layout + `.acngmeta` JSON sidecar with ETag/Last-Modified/Date validators, atomic tmp+rename writes, freshness check, `..` traversal sanitization) + `src/proxy.rs` (proxy-style absolute-URI and origin-form+Host request parsing, GET/HEAD only, host allow-list, Remap host rewrite, stale-if-error revalidation with If-None-Match/If-Modified-Since → 304 refresh, curl-backed `Fetcher` trait + `CurlFetcher`, threaded `serve` accept loop, HTTP/1.1 response writer) + `src/main.rs` CLI (`serve`, `check`; `--config`, `--bind`, `--port`, `--cache-dir`).
- **E2E verified:** local upstream via `Remap` → first GET `X-ACNG-Cache: MISS` (fetched+c stored), second GET `HIT` served from disk cache.
- **Honest limits:** no Range/206 partial responses yet, no cache-expiry sweeper, no stats endpoint; fetch path shells out to `curl` (Runner-pattern consistent with fleet).
## 2. Connections

- **Provides:** `apt-cacher`, `package-cache`, `apt-proxy`
- **Depends On:** `SigmaOS-apt`

## 3. AI Agent Rules & Competitor Parity

- Read `.agents/skills/sigmaos-apt-cacher-ng-maintenance/SKILL.md` before making changes.
- **Comparable Open-Source OS Benchmarks:** Arch pacman/libalpm + AUR, Debian trixie dpkg/apt/deb822/sbuild/lintian/piuparts/autopkgtest, LMDE/Mint apt-mint, NixOS declarative manifests, Fedora dnf, openSUSE zypper, FreeBSD pkg.
- Follow SigmaOS engineering standards: no stubs, SigmaOS identity only, single `main` branch, zero hardcoded secrets, AAA + FIRST tests.

## What's next

- Range/206 partial-content responses for large `.deb` files, cache expiry sweeper honoring MaxAge, `/accstat`-style stats endpoint, SigmaOS-ISO preseed integration.
