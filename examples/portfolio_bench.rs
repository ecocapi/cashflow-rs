//! Load test of the portfolio engine: `cargo run --release --example portfolio_bench -- deals.csv`
use cashflow::application::portfolio::{
    CurveSetTables, PortfolioStore, ValuationQuery, DEFAULT_SCHEDULE_MEMORY,
};
use cashflow::application::schedules::CashflowStore;
use cashflow::domain::cashflow::CalcConfig;
use cashflow::domain::curves::{Compounding, CurvePoint, ZeroCurve};
use cashflow::domain::indicators::IndicatorHistory;
use cashflow::infrastructure::csv_deals::parse_deal_batch;
use cashflow::infrastructure::csv_indicators::load_indicator_csv;
use cashflow::infrastructure::redis_cashflows::RedisCashflows;
use chrono::{Months, NaiveDate};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SCEN: [&str; 7] = [
    "BASE",
    "PARALLEL_UP",
    "PARALLEL_DOWN",
    "STEEPENER",
    "FLATTENER",
    "SHORT_UP",
    "SHORT_DOWN",
];

fn curve(date: NaiveDate, scenario: &str, shift: f64) -> ZeroCurve {
    let pts = [
        (30, 0.075),
        (365, 0.08),
        (1825, 0.09),
        (3650, 0.095),
        (10950, 0.1),
    ]
    .iter()
    .map(|(t, r)| CurvePoint {
        tenor_days: *t,
        zero_rate: r + shift,
    })
    .collect();
    ZeroCurve::new_named("API", date, "RUB", scenario, pts, Compounding::Annual).unwrap()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("Usage: portfolio_bench DEALS.csv [--static] [--threads N] [--expect-deals N] [--redis URL] [--memory-mb N]")?;
    let mut threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let mut static_only = false;
    let mut expected = None;
    let mut redis = None;
    let mut memory = DEFAULT_SCHEDULE_MEMORY;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--static" => static_only = true,
            "--redis" => redis = Some(args.next().ok_or("--redis requires a URL")?),
            "--memory-mb" => {
                memory = args
                    .next()
                    .ok_or("--memory-mb requires a number")?
                    .parse::<usize>()?
                    << 20
            }
            "--threads" => threads = args.next().ok_or("--threads requires a number")?.parse()?,
            "--expect-deals" => {
                let count = args
                    .next()
                    .ok_or("--expect-deals requires a number")?
                    .parse::<usize>()?;
                if count == 0 {
                    return Err("--expect-deals must be positive".into());
                }
                expected = Some(count);
            }
            _ => return Err(format!("unknown benchmark option: {flag}").into()),
        }
    }
    if threads == 0 {
        return Err("--threads must be positive".into());
    }
    let started = Instant::now();
    println!("benchmark: threads={threads}, static_only={static_only}, input={path}");
    let mut h = IndicatorHistory::new();
    load_indicator_csv(&mut h, "CBKEY1M", Path::new("data/cbkey1m.csv"))?;
    let store = match redis {
        Some(url) => {
            let redis = RedisCashflows::new(&url, Duration::from_secs(3600))?;
            Some(Arc::new(redis) as Arc<dyn CashflowStore>)
        }
        None => None,
    };
    let p = PortfolioStore::new(1, Duration::from_secs(3600))
        .with_cashflows(store, memory)
        .create(CalcConfig::default(), Arc::new(h), threads);

    let t = Instant::now();
    let mut r = csv::ReaderBuilder::new().delimiter(b';').from_path(&path)?;
    let cols: Vec<String> = r.headers()?.iter().map(String::from).collect();
    let mut rows = Vec::with_capacity(100_000);
    let flush = |rows: &mut Vec<Vec<String>>| -> Result<_, Box<dyn std::error::Error>> {
        let report = p.upload(parse_deal_batch(&cols, rows, Some("RUB"), threads)?)?;
        rows.clear();
        Ok(report)
    };
    let mut input_rows = 0;
    let mut rejected = 0;
    let mut skipped = 0;
    for rec in r.records() {
        rows.push(rec?.iter().map(String::from).collect());
        input_rows += 1;
        if rows.len() == 100_000 {
            let report = flush(&mut rows)?;
            rejected += report.rejected_total;
            skipped += report.skipped;
            if expected.is_some() && (report.rejected_total > 0 || report.skipped > 0) {
                return Err(format!(
                    "unexpected rejected or skipped rows: {:?}",
                    report.rejected.first()
                )
                .into());
            }
        }
    }
    if !rows.is_empty() {
        let report = flush(&mut rows)?;
        rejected += report.rejected_total;
        skipped += report.skipped;
        if expected.is_some() && (report.rejected_total > 0 || report.skipped > 0) {
            return Err(format!(
                "unexpected rejected or skipped rows: {:?}",
                report.rejected.first()
            )
            .into());
        }
    }
    println!(
        "upload: input={input_rows} accepted={} rejected={rejected} skipped={skipped} seconds={:.3}",
        p.deal_count(), t.elapsed().as_secs_f64()
    );
    if expected.is_some_and(|n| n != input_rows || n != p.deal_count()) {
        return Err("loaded deal count differs from --expect-deals".into());
    }

    let start = NaiveDate::from_ymd_opt(2022, 8, 31).unwrap();
    let dates: Vec<NaiveDate> = (0..if static_only { 1 } else { 13 })
        .map(|m| start + Months::new(m))
        .collect();
    let t = Instant::now();
    let s = p.seal(&dates)?;
    println!(
        "seal: valid={} reused={} failed={} warnings={} seconds={:.3}",
        s.valid,
        s.reused,
        s.failed_total,
        s.warnings_total,
        t.elapsed().as_secs_f64()
    );
    if expected.is_some_and(|n| s.valid != n || s.failed_total != 0 || s.report_dates != [start]) {
        return Err(format!(
            "invalid benchmark schedules or report date: {:?}",
            s.failures.first()
        )
        .into());
    }

    let scenario_names = if static_only {
        &SCEN[..1]
    } else {
        SCEN.as_slice()
    };
    let scen: Vec<String> = scenario_names.iter().map(|s| s.to_string()).collect();
    let cases = if static_only {
        vec![(start, 1)]
    } else {
        vec![(dates[0], 1), (dates[6], 1), (dates[6], 16)]
    };
    for (as_of, n_sets) in cases {
        let max = p.horizon_days(as_of)?;
        let sets = (0..n_sets)
            .map(|k| {
                let curves = scenario_names
                    .iter()
                    .enumerate()
                    .map(|(j, s)| curve(as_of, s, 0.001 * (j + k) as f64))
                    .collect();
                CurveSetTables::new(format!("s{k}"), curves, &scen, max)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let t = Instant::now();
        let out = p.value(&ValuationQuery {
            as_of,
            sets,
            scenarios: scen.clone(),
            sample: HashSet::new(),
            only: None,
            keep: (!static_only).then(|| as_of.to_string()),
        })?;
        println!(
            "value: as_of={as_of} sets={n_sets} valued={} matured={} failed={} base_npv={:.2} seconds={:.3}",
            out.valued, out.matured, out.failed_total, out.totals[0][0], t.elapsed().as_secs_f64()
        );
        if static_only
            && expected
                .is_some_and(|n| out.valued != n || out.matured != 0 || out.failed_total != 0)
        {
            return Err(format!("invalid benchmark valuation: {:?}", out.failures.first()).into());
        }
    }
    println!("total: seconds={:.3}", started.elapsed().as_secs_f64());
    Ok(())
}
