---
name: sigmaos-apt-cacher-ng-maintenance
description: Maintain SigmaOS-apt-cacher-ng (system): APT package-cache daemon — pull-through proxy for Debian repositories with local .deb cache, IPv6/IPv4 listener, noninteractive config
---

# SigmaOS-apt-cacher-ng Maintenance & Parity Skill

Use this skill whenever modifying `SigmaOS-apt-cacher-ng` code, manifests, tests, or documentation.

## 1. Current Component Status (Observed)

- **Component:** `SigmaOS-apt-cacher-ng` · **Version:** `0.1.0` · **Category:** `system` · **Maturity:** `Beta`
- **Primary Language:** `Rust` · **Source Files:** 5 (1524 non-empty LOC) · **Dedicated Test Files:** 1
- **Rust Safety Guard (`#![forbid(unsafe_code)]`):** Yes
- **Provides:** `apt-cacher`, `package-cache`, `apt-proxy`
- **Depends On:** `SigmaOS-apt`
- **Test Evidence:** 15 AAA lib tests + 5 CLI integration tests; fmt/clippy clean; HTTP `Range` (`206`/`416`), `sweep` expiry (`--dry-run`/`--json`), `/_stats` + `/acng-report.html`, e2e remap fetch -> MISS store -> HIT serve
- **Next Milestone:** `SigmaOS-pkgs-deb` container build integration (`SIGMAOS_APT_PROXY` already wired in `SigmaOS-ISO`)

## 2. Source of Truth

- `COMPONENT.toml`: component contract (`provides`, `depends_on`), version, and maturity.
- `STATUS.md` & `wiki/`: current working status, connections, and dated roadmap.
- `tools-sigmaos.sh`: fleet interconnect hook.
- Key source files: `src/cache.rs`, `src/config.rs`, `src/lib.rs`, `src/main.rs`, `src/proxy.rs`

## 3. Domain Rules & Open-Source OS Parity (Package Management & Distro Parity)

- **Competitor Parity Benchmarks (Internal Reference Only):** Arch pacman/libalpm + AUR, Debian trixie dpkg/apt/deb822/sbuild/lintian/piuparts/autopkgtest, LMDE/Mint apt-mint, NixOS declarative manifests, Fedora dnf, openSUSE zypper, FreeBSD pkg.
- **SigmaOS Core Mandates:**
  - **No Demo & No Stub:** ship real, tested code; never leave `todo!()` or dummy outputs.
  - **SigmaOS Identity Only:** never leak upstream/external project names into shipped code, comments, or UI. Maintain `GPL-3.0-or-later`.
  - **SOLID, GRASP & Systems Discipline:** Single Responsibility, Open/Closed, Liskov Substitution, Interface Segregation, Dependency Inversion, Separation of Mechanism & Policy, Law of Demeter, CQS/CQRS, Composition over Inheritance, Gall's Law, Power of Ten, Deutsch Limit, Rule of Three, Boy Scout Rule, FIRST + AAA, Zero-Copy streaming, Fail-Fast, Secure Defaults, DRY/KISS/YAGNI.
  - **Git & Security Hygiene:** single `main` branch (feature branches only for isolated tests, merged after passing), zero hardcoded secrets, no stale tags/releases.
- **Domain-Specific Rules:**
  - Validate package names, versions, architectures, and archive paths; reject `/` or `..` path traversal and untrusted symlinks.
  - Pin named suites (`trixie`, never floating `stable`), use `deb822` `.sources` with `signed-by=` keyrings (never `apt-key`), and record `SOURCE_DATE_EPOCH`.
  - Never bypass cryptographic signature or checksum verification by default; fail closed on malformed manifests or bad hashes.
  - Use atomic temp-file + fsync + rename for package database and state mutations with RAII rollback on error.
  - Preserve `sigmaos-pm` dispatcher compatibility and fallback bridges across Arch/Debian/Mint/RHEL/SUSE/Nix/BSD.

## 4. Known Gaps & Competitor Parity Checklist

- [ ] Verify lockfile/manifest/`deb822` parsing, checksum validation, and failure-path tests.
- [ ] Maintain CLI flag parity (`--dry-run`, `--arch`, `--json`, `-h/--help`).
- [ ] Keep `COMPONENT.toml` `[contract]` `provides`/`depends_on` synced with `SigmaOS/COMPONENTS.toml`.

## 5. Mandatory Verification Gate

Run these checks before committing or marking any change done (never report a check as passing unless run on the final tree):

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build
cargo test
```

When `[contract]` (`provides` or `depends_on`) changes, also run `make verify` in `SigmaOS`.
