//! Schedules kept between valuations and runs must be the ones `build_cashflows` gives.

use cashflow::application::portfolio::{
    CurveSetTables, Portfolio, PortfolioStore, SealReport, ValuationQuery,
};
use cashflow::application::schedules::{
    deal_rows, load_block, load_set, CashflowStore, FlowKind, ScheduleBlock,
};
use cashflow::domain::cashflow::{build_cashflows, CalcConfig};
use cashflow::domain::curves::{Compounding, CurvePoint, ZeroCurve};
use cashflow::domain::error::{Error, Result};
use cashflow::domain::indicators::IndicatorHistory;
use cashflow::domain::model::{Deal, EventType};
use cashflow::infrastructure::csv_deals::{parse_deal_batch, parse_deals};
use cashflow::infrastructure::csv_indicators::load_indicator_csv;
use chrono::NaiveDate;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DEALS: &str = "data/prepayments_deals.csv";
const ROOMY: usize = 1 << 30;

#[derive(Default)]
struct Memory(Mutex<HashMap<String, Vec<u8>>>);

impl CashflowStore for Memory {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn put(&self, key: &str, value: &[u8]) -> Result<()> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
}

struct Down;

impl CashflowStore for Down {
    fn get(&self, _: &str) -> Result<Option<Vec<u8>>> {
        Err(Error::new("down"))
    }
    fn put(&self, _: &str, _: &[u8]) -> Result<()> {
        Err(Error::new("down"))
    }
}

fn d(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn indicators() -> Arc<IndicatorHistory> {
    let mut h = IndicatorHistory::new();
    load_indicator_csv(&mut h, "CBKEY1M", Path::new("data/cbkey1m.csv")).unwrap();
    Arc::new(h)
}

fn block() -> (Vec<Deal>, ScheduleBlock) {
    let mut deals = parse_deals(Path::new(DEALS)).unwrap();
    deals.sort_by_key(|x| x.deal_id);
    let block = ScheduleBlock::build(&deals, &indicators(), &CalcConfig::default());
    (deals, block)
}

fn sealed(
    store: Option<Arc<dyn CashflowStore>>,
    memory: usize,
    cfg: CalcConfig,
    reversed: bool,
) -> (Arc<Portfolio>, SealReport) {
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path(DEALS)
        .unwrap();
    let cols: Vec<String> = r.headers().unwrap().iter().map(String::from).collect();
    let mut rows: Vec<Vec<String>> = r
        .records()
        .map(|x| x.unwrap().iter().map(String::from).collect())
        .collect();
    if reversed {
        rows.reverse();
    }
    let p = PortfolioStore::new(1, Duration::from_secs(60))
        .with_cashflows(store, memory)
        .create(cfg, indicators(), 2);
    p.upload(parse_deal_batch(&cols, &rows, Some("RUB"), 2).unwrap())
        .unwrap();
    let report = p.seal(&[d("2022-08-31")]).unwrap();
    (p, report)
}

fn npv(p: &Portfolio, as_of: &str) -> f64 {
    let scenarios = vec!["BASE".to_string()];
    let points = [(90, 0.08), (3650, 0.09)].map(|(tenor_days, zero_rate)| CurvePoint {
        tenor_days,
        zero_rate,
    });
    let curve = ZeroCurve::new_named(
        "API",
        d(as_of),
        "RUB",
        "BASE",
        points.to_vec(),
        Compounding::Annual,
    )
    .unwrap();
    let q = ValuationQuery {
        as_of: d(as_of),
        sets: vec![CurveSetTables::new("own".into(), vec![curve], &scenarios, 20_000).unwrap()],
        scenarios,
        sample: HashSet::new(),
        only: None,
        keep: None,
    };
    p.value(&q).unwrap().totals[0][0]
}

#[test]
fn a_block_holds_the_payments_of_every_deal() {
    let (deals, block) = block();
    let (ind, cfg) = (indicators(), CalcConfig::default());
    for (i, deal) in deals.iter().enumerate() {
        let Ok(flows) = build_cashflows(deal, ind.as_ref(), &cfg) else {
            assert!(block.failure(i).is_some());
            continue;
        };
        let sum = |kind| -> f64 {
            block
                .flows(i)
                .filter(|f| f.kind == kind)
                .map(|f| f.amount)
                .sum()
        };
        let want = |kind| -> f64 {
            flows
                .iter()
                .filter(|f| f.event_type == kind)
                .map(|f| f.principal_cf + f.interest_cf)
                .sum()
        };
        assert_eq!(sum(FlowKind::Principal), want(EventType::Principal));
        assert_eq!(sum(FlowKind::Interest), want(EventType::Interest));
        assert_eq!(sum(FlowKind::Prepayment), want(EventType::Prepayment));
        let rows = deal_rows(&block, i);
        assert!(
            rows.last().unwrap().balance.abs() < 0.01,
            "{}",
            deal.deal_id
        );
    }
}

#[test]
fn encoding_is_lossless_and_damage_is_an_error() {
    let (_, block) = block();
    let bytes = block.encode();
    assert_eq!(ScheduleBlock::decode(&bytes).unwrap(), block);
    for cut in [0, 3, 12, bytes.len() / 2, bytes.len() - 1] {
        assert!(ScheduleBlock::decode(&bytes[..cut]).is_err(), "cut={cut}");
    }
    for at in (0..bytes.len()).step_by(97) {
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x10;
        // a few header bits mean nothing to zstd: then the block is whole
        assert!(
            ScheduleBlock::decode(&damaged).map_or(true, |b| b == block),
            "at={at}"
        );
    }
}

#[test]
fn values_do_not_depend_on_where_schedules_come_from() {
    let store: Arc<dyn CashflowStore> = Arc::new(Memory::default());
    let cfg = CalcConfig::default();
    let (plain, report) = sealed(None, ROOMY, cfg.clone(), false);
    assert_eq!(report.cashflows, None);
    let want = ["2022-08-31", "2023-02-28"].map(|day| npv(&plain, day));

    let cases = [
        ("rebuilt", None, 0),
        ("cold", Some(store.clone()), ROOMY),
        ("warm", Some(store.clone()), ROOMY),
        ("read back", Some(store), 0),
        ("store is down", Some(Arc::new(Down) as _), 0),
    ];
    for (name, store, memory) in cases {
        let (p, _) = sealed(store, memory, cfg.clone(), false);
        assert_eq!(
            ["2022-08-31", "2023-02-28"].map(|day| npv(&p, day)),
            want,
            "{name}"
        );
    }
}

#[test]
fn damaged_schedules_are_built_again() {
    let memory = Arc::new(Memory::default());
    let store = || Some(memory.clone() as Arc<dyn CashflowStore>);
    let cfg = CalcConfig::default();
    let (p, _) = sealed(store(), 0, cfg.clone(), false);
    let want = npv(&p, "2022-08-31");
    for value in memory.0.lock().unwrap().values_mut() {
        let middle = value.len() / 2;
        value[middle] ^= 0xff;
    }
    assert_eq!(npv(&p, "2022-08-31"), want);

    let (p, report) = sealed(store(), 0, cfg, false);
    assert_eq!(report.reused, 0);
    assert_eq!(npv(&p, "2022-08-31"), want);
}

#[test]
fn the_same_portfolio_is_found_again_in_any_upload_order() {
    let store: Arc<dyn CashflowStore> = Arc::new(Memory::default());
    let cfg = CalcConfig::default();
    let (_, first) = sealed(Some(store.clone()), ROOMY, cfg.clone(), false);
    let (_, second) = sealed(Some(store.clone()), ROOMY, cfg.clone(), true);
    assert_eq!(first.reused, 0);
    assert_eq!(second.reused, second.valid + second.failed_total);
    assert_eq!(first.cashflows, second.cashflows);

    let set = load_set(store.as_ref(), &first.cashflows.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(set.deals, first.valid);
    let repaid: f64 = set
        .months
        .iter()
        .map(|m| m.paid.principal + m.paid.prepayment)
        .sum();
    assert!((repaid - set.outstanding).abs() < 1e-6 * set.outstanding);
    let at = &set.blocks[0];
    let block = load_block(store.as_ref(), &at.key).unwrap().unwrap();
    assert_eq!(block.position(at.first), Some(0));
    assert!(set.block_of(at.last + 1).is_none());
}

#[test]
fn a_store_that_is_down_gives_no_id() {
    let (_, report) = sealed(Some(Arc::new(Down)), ROOMY, CalcConfig::default(), false);
    assert!(report.valid > 0);
    assert_eq!(report.cashflows, None);
}
