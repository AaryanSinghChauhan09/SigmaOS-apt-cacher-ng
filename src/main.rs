#![forbid(unsafe_code)]

//! sigmaos-apt-cacher-ng — APT pull-through cache daemon.

use sigmaos_apt_cacher_ng_lib::cache::Cache;
use sigmaos_apt_cacher_ng_lib::config::load_config;
use sigmaos_apt_cacher_ng_lib::proxy::{serve, CurlFetcher, Proxy};
use sigmaos_apt_cacher_ng_lib::VERSION;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const PROG: &str = "sigmaos-apt-cacher-ng";
const DEFAULT_CONFIG: &str = "/etc/sigmaos/apt-cacher-ng.conf";

fn usage() -> &'static str {
    "Usage:\n  sigmaos-apt-cacher-ng serve [options]     run the cache daemon\n  sigmaos-apt-cacher-ng check [--config f]    validate config, print summary\n  sigmaos-apt-cacher-ng sweep [options]     expire cached objects past MaxAge\n\nOptions:\n  --config <path>    config file (default /etc/sigmaos/apt-cacher-ng.conf)\n  --bind <addr>      override BindAddress\n  --port <n>         override Port\n  --cache-dir <dir>  override CacheDir\n  --dry-run          report expired entries without deleting (sweep)\n  --json             emit JSON summary (sweep)\n  --foreground       log to stderr (default)\n  -h, --help         this help\n  -V, --version      version\n"
}

struct ServeOpts {
    config: PathBuf,
    bind: Option<String>,
    port: Option<u16>,
    cache_dir: Option<PathBuf>,
    dry_run: bool,
    json: bool,
}

fn parse_opts(args: &[String]) -> Result<ServeOpts, String> {
    let mut o = ServeOpts {
        config: PathBuf::from(DEFAULT_CONFIG),
        bind: None,
        port: None,
        cache_dir: None,
        dry_run: false,
        json: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                o.config = PathBuf::from(args.get(i).ok_or("--config needs a value")?);
            }
            "--bind" => {
                i += 1;
                o.bind = Some(args.get(i).ok_or("--bind needs a value")?.clone());
            }
            "--port" => {
                i += 1;
                o.port = Some(
                    args.get(i)
                        .ok_or("--port needs a value")?
                        .parse::<u16>()
                        .map_err(|_| "--port must be numeric".to_string())?,
                );
            }
            "--cache-dir" => {
                i += 1;
                o.cache_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--cache-dir needs a value")?,
                ));
            }
            "--foreground" => {}
            "--dry-run" => o.dry_run = true,
            "--json" => o.json = true,
            "-h" | "--help" => return Err("__help".to_string()),
            "-V" | "--version" => return Err("__version".to_string()),
            s => return Err(format!("unknown option: {s}")),
        }
        i += 1;
    }
    Ok(o)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    }
    let sub = args[0].as_str();
    if sub == "-h" || sub == "--help" {
        print!("{PROG} v{VERSION}\n{}", usage());
        return ExitCode::SUCCESS;
    }
    if sub == "-V" || sub == "--version" {
        println!("{PROG} {VERSION}");
        return ExitCode::SUCCESS;
    }
    if !matches!(sub, "serve" | "check" | "sweep") {
        eprintln!("{PROG}: unknown command '{sub}'\n{}", usage());
        return ExitCode::from(2);
    }
    let opts = match parse_opts(&args[1..]) {
        Ok(o) => o,
        Err(e) if e == "__help" => {
            print!("{PROG} v{VERSION}\n{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(e) if e == "__version" => {
            println!("{PROG} {VERSION}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{PROG}: {e}");
            return ExitCode::from(2);
        }
    };

    let mut cfg = match load_config(&opts.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{PROG}: {e}");
            return ExitCode::from(1);
        }
    };
    if let Some(b) = opts.bind {
        cfg.bind_address = b;
    }
    if let Some(p) = opts.port {
        cfg.port = p;
    }
    if let Some(d) = opts.cache_dir {
        cfg.cache_dir = d;
    }
    for w in &cfg.warnings {
        eprintln!("{PROG}: warning: {w}");
    }

    if sub == "check" {
        println!("{PROG}: config OK");
        println!("  bind:      {}:{}", cfg.bind_address, cfg.port);
        println!("  cache_dir: {}", cfg.cache_dir.display());
        println!("  max_age:   {}s", cfg.max_age_secs);
        println!("  remaps:    {}", cfg.remap.len());
        println!("  warnings:  {}", cfg.warnings.len());
        return ExitCode::SUCCESS;
    }

    if sub == "sweep" {
        let cache = Cache::new(&cfg);
        return match cache.sweep_expired(opts.dry_run) {
            Ok(rep) => {
                if opts.json {
                    println!(
                        "{{\"scanned\":{},\"removed\":{},\"bytes_reclaimed\":{},\"dry_run\":{}}}",
                        rep.scanned, rep.removed, rep.bytes_reclaimed, rep.dry_run
                    );
                } else {
                    println!(
                        "{PROG}: sweep scanned={} removed={} bytes_reclaimed={} dry_run={}",
                        rep.scanned, rep.removed, rep.bytes_reclaimed, rep.dry_run
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{PROG}: sweep failed: {e}");
                ExitCode::from(1)
            }
        };
    }

    // serve
    let scratch = cfg.cache_dir.join(".scratch");
    let fetcher = CurlFetcher::new(scratch);
    let proxy = Arc::new(Proxy::new(cfg.clone(), Box::new(fetcher)));
    let addr = format!("{}:{}", cfg.bind_address, cfg.port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{PROG}: cannot bind {addr}: {e}");
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "{PROG}: listening on {addr}, cache {}",
        cfg.cache_dir.display()
    );
    if let Err(e) = serve(listener, proxy) {
        eprintln!("{PROG}: serve failed: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
