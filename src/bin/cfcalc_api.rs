//! HTTP server for the calculator.
//!
//! Environment:
//! - `CFCALC_ADDR`       listen address (default `0.0.0.0:8080`);
//! - `CFCALC_INDICATORS` default indicator histories, `CODE=FILE[,CODE=FILE]`
//!   (default `CBKEY1M=data/cbkey1m.csv`);
//! - `CFCALC_THREADS`    worker threads per request (default: all cores);
//! - `CFCALC_MAX_PORTFOLIOS` uploaded portfolios kept in memory (default 4);
//! - `CFCALC_PORTFOLIO_IDLE_S` drop a portfolio idle this long (default 7200);
//! - `CFCALC_PREPAYMENT` prepayment when a request does not say: `off` (default),
//!   `standard`, or `CODE=CPR[,CODE=CPR]` on top of the standard rates;
//! - `CFCALC_CURVES_URL` curve service (curve-parser) for requests that take its curves;
//! - `CFCALC_CURVES_TIMEOUT_S` its timeout (default 20);
//! - `CFCALC_REDIS_URL` Redis for cash flows between runs (unset: not kept);
//! - `CFCALC_CASHFLOW_TTL_H` drop cash flows nobody read for this long (default 720);
//! - `CFCALC_SCHEDULE_MEMORY_MB` memory one portfolio may take for its schedules (default 512).

use cashflow::application::portfolio::PortfolioStore;
use cashflow::application::schedules::CashflowStore;
use cashflow::domain::indicators::IndicatorHistory;
use cashflow::domain::prepayment::PrepaymentPolicy;
use cashflow::infrastructure::csv_indicators::load_indicator_csv;
use cashflow::infrastructure::curve_service::CurveService;
use cashflow::infrastructure::redis_cashflows::RedisCashflows;
use cashflow::interfaces::http::{router, AppState};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.into())
}

#[tokio::main]
async fn main() {
    let addr = env_or("CFCALC_ADDR", "0.0.0.0:8080");
    let spec = env_or("CFCALC_INDICATORS", "CBKEY1M=data/cbkey1m.csv");
    let threads = std::env::var("CFCALC_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        });

    let mut indicators = IndicatorHistory::new();
    for item in spec.split(',').filter(|s| !s.trim().is_empty()) {
        let Some((code, path)) = item.split_once('=') else {
            eprintln!("CFCALC_INDICATORS expects CODE=FILE, got {item:?}");
            std::process::exit(2);
        };
        if let Err(e) = load_indicator_csv(&mut indicators, code.trim(), Path::new(path.trim())) {
            eprintln!("cannot load indicator {code}: {e}");
            std::process::exit(2);
        }
    }

    let max_portfolios = env_or("CFCALC_MAX_PORTFOLIOS", "4").parse().unwrap_or(4);
    let idle = env_or("CFCALC_PORTFOLIO_IDLE_S", "7200")
        .parse()
        .unwrap_or(7200);
    let prepayment = match env_or("CFCALC_PREPAYMENT", "off").trim() {
        "off" | "none" | "0" => None,
        spec => {
            let spec = if spec.eq_ignore_ascii_case("standard") {
                ""
            } else {
                spec
            };
            match PrepaymentPolicy::parse(spec) {
                Ok(p) => Some(Arc::new(p)),
                Err(e) => {
                    eprintln!("CFCALC_PREPAYMENT: {e}");
                    std::process::exit(2);
                }
            }
        }
    };
    let curves_timeout = env_or("CFCALC_CURVES_TIMEOUT_S", "20")
        .parse()
        .unwrap_or(20);
    let curve_service = std::env::var("CFCALC_CURVES_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|url| Arc::new(CurveService::new(&url, Duration::from_secs(curves_timeout))));
    let ttl_h: u64 = env_or("CFCALC_CASHFLOW_TTL_H", "720")
        .parse()
        .unwrap_or(720);
    let memory_mb: usize = env_or("CFCALC_SCHEDULE_MEMORY_MB", "512")
        .parse()
        .unwrap_or(512);
    let cashflows = match env_or("CFCALC_REDIS_URL", "").trim() {
        "" => None,
        url => match RedisCashflows::new(url, Duration::from_secs(ttl_h.max(1) * 3600)) {
            Ok(store) => Some(Arc::new(store) as Arc<dyn CashflowStore>),
            Err(e) => {
                eprintln!("CFCALC_REDIS_URL: {e}");
                std::process::exit(2);
            }
        },
    };
    let app = router(AppState {
        indicators: Arc::new(indicators),
        threads,
        portfolios: Arc::new(
            PortfolioStore::new(max_portfolios, Duration::from_secs(idle))
                .with_cashflows(cashflows, memory_mb * 1024 * 1024),
        ),
        prepayment,
        curve_service,
    });
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot bind {addr}: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("cfcalc-api listening on {addr} (threads={threads})");
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}
