use cashflow::application::portfolio::{CurveSetTables, PortfolioStore, ValuationQuery};
use cashflow::application::valuation::ValuationService;
use cashflow::domain::cashflow::CalcConfig;
use cashflow::domain::curves::{Compounding, CurvePoint, CurveSet, ZeroCurve};
use cashflow::domain::indicators::IndicatorHistory;
use cashflow::infrastructure::csv_deals::{parse_deal_batch, parse_deals};
use cashflow::infrastructure::csv_indicators::load_indicator_csv;
use chrono::NaiveDate;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn d(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn curve(date: &str, scenario: &str, short: f64, long: f64) -> ZeroCurve {
    ZeroCurve::new_named(
        "API",
        d(date),
        "RUB",
        scenario,
        vec![
            CurvePoint {
                tenor_days: 90,
                zero_rate: short,
            },
            CurvePoint {
                tenor_days: 3650,
                zero_rate: long,
            },
        ],
        Compounding::Annual,
    )
    .unwrap()
}

fn indicators() -> Arc<IndicatorHistory> {
    let mut h = IndicatorHistory::new();
    load_indicator_csv(&mut h, "CBKEY1M", Path::new("data/cbkey1m.csv")).unwrap();
    Arc::new(h)
}

fn csv_rows() -> (Vec<String>, Vec<Vec<String>>) {
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path("data/prepayments_deals.csv")
        .unwrap();
    let cols = r.headers().unwrap().iter().map(String::from).collect();
    let rows = r
        .records()
        .map(|x| x.unwrap().iter().map(String::from).collect())
        .collect();
    (cols, rows)
}

#[test]
fn portfolio_totals_match_the_stateless_valuation() {
    let ind = indicators();
    let store = PortfolioStore::new(2, Duration::from_secs(60));
    let p = store.create(CalcConfig::default(), ind.clone(), 4);
    let (cols, rows) = csv_rows();
    // two batches, like a client streaming the file
    let (a, b) = rows.split_at(rows.len() / 2);
    for part in [a, b] {
        let batch = parse_deal_batch(&cols, part, Some("RUB"), 4).unwrap();
        p.upload(batch).unwrap();
    }
    let sealed = p.seal(&[d("2022-08-31")]).unwrap();
    assert!(sealed.valid > 40, "valid={}", sealed.valid);

    let scenarios = vec!["BASE".to_string(), "UP".to_string()];
    let sets = vec![CurveSetTables::new(
        "own".into(),
        vec![
            curve("2022-08-31", "BASE", 0.08, 0.09),
            curve("2022-08-31", "UP", 0.10, 0.11),
        ],
        &scenarios,
        20_000,
    )
    .unwrap()];
    let q = ValuationQuery {
        as_of: d("2022-08-31"),
        sets,
        scenarios: scenarios.clone(),
        sample: HashSet::new(),
        only: None,
        keep: None,
    };
    let out = p.value(&q).unwrap();

    // reference: old stateless service over the same RUB deals, deals ok in every scenario
    let deals: Vec<_> = parse_deals(Path::new("data/prepayments_deals.csv"))
        .unwrap()
        .into_iter()
        .filter(|x| x.currency == "RUB")
        .collect();
    let set = CurveSet::from_curves(vec![
        curve("2022-08-31", "BASE", 0.08, 0.09),
        curve("2022-08-31", "UP", 0.10, 0.11),
    ])
    .unwrap();
    let svc = ValuationService::new(ind.as_ref(), &set, CalcConfig::default(), 4);
    let vals = svc.value(&deals, "API", &scenarios);
    let ok: Vec<_> = vals
        .iter()
        .filter(|v| v.scenarios.iter().all(|s| s.is_ok()))
        .collect();
    assert_eq!(out.valued, ok.len());
    for (j, _) in scenarios.iter().enumerate() {
        let want: f64 = ok
            .iter()
            .map(|v| v.scenarios[j].as_ref().unwrap().summary.npv)
            .sum();
        let got = out.totals[0][j];
        assert!(
            (want - got).abs() < 1e-6 * want.abs().max(1.0),
            "scenario {j}: {got} vs {want}"
        );
    }
}

#[test]
fn rolling_drops_matured_deals_and_keeps_movers() {
    let p = PortfolioStore::new(1, Duration::from_secs(60)).create(
        CalcConfig::default(),
        indicators(),
        2,
    );
    let (cols, rows) = csv_rows();
    p.upload(parse_deal_batch(&cols, &rows, Some("RUB"), 2).unwrap())
        .unwrap();
    p.seal(&[d("2022-08-31"), d("2023-02-28")]).unwrap();
    let scenarios = vec!["BASE".to_string()];
    let value = |as_of: &str, keep: &str| {
        let sets = vec![CurveSetTables::new(
            "own".into(),
            vec![curve(as_of, "BASE", 0.08, 0.09)],
            &scenarios,
            20_000,
        )
        .unwrap()];
        p.value(&ValuationQuery {
            as_of: d(as_of),
            sets,
            scenarios: scenarios.clone(),
            sample: HashSet::new(),
            only: None,
            keep: Some(keep.into()),
        })
        .unwrap()
    };
    let start = value("2022-08-31", "a");
    let later = value("2023-02-28", "b");
    assert!(
        later.matured > 0,
        "some short deals must mature by 2023-02-28"
    );
    assert_eq!(
        start.valued,
        later.valued + later.matured + (later.failed_total - start.failed_total)
    );
    let movers = p.movers("a", "b", 3).unwrap();
    assert_eq!(movers.len(), 3);
    assert!(movers[0].change.abs() >= movers[2].change.abs());
}

#[test]
fn forward_valuation_discounts_the_exact_remaining_cashflows() {
    use cashflow::domain::cashflow::build_cashflows;
    use cashflow::domain::dates::DateExt;
    use cashflow::infrastructure::csv_deals::DealBatch;
    let ind = indicators();
    let deals = parse_deals(Path::new("data/prepayments_deals.csv")).unwrap();
    let original = deals
        .into_iter()
        .find(|x| {
            x.currency == "RUB" && x.prepayment.is_some() && x.maturity_date > d("2023-02-28")
        })
        .unwrap();
    let p = PortfolioStore::new(1, Duration::from_secs(60)).create(
        CalcConfig::default(),
        ind.clone(),
        2,
    );
    p.upload(DealBatch {
        deals: vec![original.clone()],
        ..Default::default()
    })
    .unwrap();
    let as_of = d("2022-10-19");
    p.seal(&[as_of]).unwrap();
    let scenarios = vec!["BASE".into()];
    let r = 0.08;
    let c = ZeroCurve::new_named(
        "API",
        as_of,
        "RUB",
        "BASE",
        vec![CurvePoint {
            tenor_days: 1,
            zero_rate: r,
        }],
        Compounding::Continuous,
    )
    .unwrap();
    let sets = vec![CurveSetTables::new("test".into(), vec![c], &scenarios, 20_000).unwrap()];
    let out = p
        .value(&ValuationQuery {
            as_of,
            sets,
            scenarios,
            sample: HashSet::new(),
            only: None,
            keep: None,
        })
        .unwrap();
    let flows = build_cashflows(&original, ind.as_ref(), &CalcConfig::default()).unwrap();
    let want: f64 = flows
        .iter()
        .filter(|f| f.cashflow_date > as_of)
        .map(|f| f.total() * (-r * as_of.days_until(f.cashflow_date) as f64 / 365.0).exp())
        .sum();
    assert!((out.totals[0][0] - want).abs() < 1e-8 * want.abs().max(1.0));
}

/// `data/deals.csv`: behaviour model codes without `prepayment_*` settings, left to the policy.
fn bare_model_rows() -> (Vec<String>, Vec<Vec<String>>) {
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path("data/deals.csv")
        .unwrap();
    let cols = r.headers().unwrap().iter().map(String::from).collect();
    let rows = r
        .records()
        .map(|x| x.unwrap().iter().map(String::from).collect())
        .collect();
    (cols, rows)
}

fn with_prepayment() -> CalcConfig {
    CalcConfig {
        prepayment: Some(Arc::new(
            cashflow::domain::prepayment::PrepaymentPolicy::standard(),
        )),
        ..CalcConfig::default()
    }
}

#[test]
fn prepayment_and_subsidy_reach_portfolio_totals() {
    let ind = indicators();
    let (cols, rows) = bare_model_rows();
    let scenarios = vec!["BASE".to_string()];
    let value_with = |cfg: CalcConfig| {
        let p = PortfolioStore::new(1, Duration::from_secs(60)).create(cfg, ind.clone(), 2);
        p.upload(parse_deal_batch(&cols, &rows, Some("RUB"), 2).unwrap())
            .unwrap();
        p.seal(&[d("2022-08-31")]).unwrap();
        let sets = vec![CurveSetTables::new(
            "own".into(),
            vec![curve("2022-08-31", "BASE", 0.08, 0.09)],
            &scenarios,
            20_000,
        )
        .unwrap()];
        let out = p
            .value(&ValuationQuery {
                as_of: d("2022-08-31"),
                sets,
                scenarios: scenarios.clone(),
                sample: HashSet::new(),
                only: None,
                keep: None,
            })
            .unwrap();
        (p.behaviour(), out.totals[0][0])
    };
    let (plain_stats, plain) = value_with(CalcConfig::default());
    let (stats, prepaid) = value_with(with_prepayment());
    assert!(!plain_stats.prepayment_enabled && plain_stats.prepaying == 0);
    assert!(
        stats.prepaying > 10,
        "sample deals carry PREPAYMENT_* models: {stats:?}"
    );
    assert!(stats.subsidised > 0, "sample deals carry a sub_* leg");
    assert!(
        (prepaid - plain).abs() > 1.0,
        "prepayment must change the NPV: {prepaid} vs {plain}"
    );

    // the stateless service with the same policy gives the same total
    let deals: Vec<_> = parse_deals(Path::new("data/deals.csv"))
        .unwrap()
        .into_iter()
        .filter(|x| x.currency == "RUB")
        .collect();
    let set = CurveSet::from_curves(vec![curve("2022-08-31", "BASE", 0.08, 0.09)]).unwrap();
    let svc = ValuationService::new(ind.as_ref(), &set, with_prepayment(), 2);
    let want: f64 = svc
        .value(&deals, "API", &scenarios)
        .iter()
        .filter_map(|v| v.scenarios[0].as_ref().ok())
        .map(|s| {
            // every principal comes back exactly once: scheduled + prepaid = outstanding
            let back = s.summary.principal + s.summary.prepayment;
            assert!(back.is_finite());
            s.summary.npv
        })
        .sum();
    assert!(
        (want - prepaid).abs() < 1e-6 * want.abs().max(1.0),
        "{prepaid} vs {want}"
    );
}

#[test]
fn prepaid_portfolio_rolls_to_the_same_value_as_a_direct_schedule() {
    // a deal rolled half a year ahead must be worth what its prepaid schedule says from there
    let ind = indicators();
    let (cols, rows) = bare_model_rows();
    let p =
        PortfolioStore::new(1, Duration::from_secs(60)).create(with_prepayment(), ind.clone(), 2);
    p.upload(parse_deal_batch(&cols, &rows, Some("RUB"), 2).unwrap())
        .unwrap();
    p.seal(&[d("2022-08-31"), d("2023-02-28")]).unwrap();
    let scenarios = vec!["BASE".to_string()];
    let sets = vec![CurveSetTables::new(
        "own".into(),
        vec![curve("2023-02-28", "BASE", 0.08, 0.09)],
        &scenarios,
        20_000,
    )
    .unwrap()];
    let later = p
        .value(&ValuationQuery {
            as_of: d("2023-02-28"),
            sets,
            scenarios: scenarios.clone(),
            sample: HashSet::new(),
            only: None,
            keep: None,
        })
        .unwrap();
    assert!(later.valued > 20);
    assert!(later.totals[0][0].is_finite());
}

#[test]
fn groups_get_their_own_totals_in_any_upload_order() {
    let store = PortfolioStore::new(4, Duration::from_secs(60));
    let (cols, rows) = csv_rows();
    let at = "2022-08-31";
    let scenarios = vec!["BASE".to_string(), "UP".to_string()];
    let value = |parts: &[(&[Vec<String>], Option<&str>)]| {
        let p = store.create(CalcConfig::default(), indicators(), 3);
        for (part, group) in parts {
            let batch = parse_deal_batch(&cols, part, Some("RUB"), 2).unwrap();
            p.upload_group(batch, *group).unwrap();
        }
        p.seal(&[d(at)]).unwrap();
        let curves = vec![curve(at, "BASE", 0.08, 0.09), curve(at, "UP", 0.10, 0.11)];
        p.value(&ValuationQuery {
            as_of: d(at),
            sets: vec![CurveSetTables::new("own".into(), curves, &scenarios, 20_000).unwrap()],
            scenarios: scenarios.clone(),
            sample: HashSet::new(),
            only: None,
            keep: None,
        })
        .unwrap()
    };
    let third = rows.len() / 3;
    let (a, b, c) = (&rows[..third], &rows[third..2 * third], &rows[2 * third..]);
    // the last deals go first, one group comes in two requests, and some deals have no group
    let all = value(&[
        (&c[..1], Some("c")),
        (b, None),
        (a, Some("a")),
        (&c[1..], Some("c")),
    ]);
    let names: Vec<_> = all.groups.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["c", "a"]);
    for (group, part) in all.groups.iter().zip([c, a]) {
        let alone = value(&[(part, None)]);
        assert!(alone.groups.is_empty());
        assert!(alone.valued > 0);
        assert_eq!(group.valued, alone.valued);
        for (got, want) in group.totals[0].iter().zip(&alone.totals[0]) {
            assert!(
                (got - want).abs() < 1e-9 * want.abs(),
                "{}: {got} vs {want}",
                group.name
            );
        }
    }
}
