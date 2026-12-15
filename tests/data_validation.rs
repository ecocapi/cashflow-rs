mod common;
use cashflow::domain::cashflow::CalcConfig;
use cashflow::domain::indicators::IndicatorHistory;
use cashflow::domain::valuation::calculate_deal;
use cashflow::infrastructure::csv_deals::{for_each_deal_batch, parse_deal_batch, parse_deals};
use cashflow::infrastructure::csv_indicators::load_indicator_csv;
use common::*;
use std::path::Path;

fn table(path: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path(path)
        .unwrap();
    let cols = r.headers().unwrap().iter().map(String::from).collect();
    let rows = r
        .records()
        .map(|r| r.unwrap().iter().map(String::from).collect())
        .collect();
    (cols, rows)
}

#[test]
fn original_data_accepts_simple_without_behavioral_prepayment_and_leaves_bare_models_to_the_policy()
{
    // Merge of `integration`: a behaviour model without `prepayment_*` settings is no longer
    // rejected; the request's prepayment policy (CPR per model code) decides, and without a
    // policy the deal keeps its contractual schedule.
    let (cols, rows) = table("data/deals.csv");
    assert_eq!(rows.len(), 55);
    let batch = parse_deal_batch(&cols, &rows, None, 4).unwrap();
    assert_eq!(batch.deals.len(), 55);
    assert!(batch.rejected.is_empty());
    assert_eq!(
        batch
            .deals
            .iter()
            .filter(|x| x
                .warnings
                .iter()
                .any(|w| w.code == "simple_prepayment_ignored"))
            .count(),
        7
    );
    let bare: Vec<_> = batch
        .deals
        .iter()
        .filter(|x| x.behavior_model.is_some() && x.prepayment.is_none())
        .collect();
    assert_eq!(bare.len(), 20);
    let mut ind = IndicatorHistory::new();
    load_indicator_csv(&mut ind, "CBKEY1M", Path::new("data/cbkey1m.csv")).unwrap();
    let policy = CalcConfig {
        prepayment: Some(std::sync::Arc::new(
            cashflow::domain::prepayment::PrepaymentPolicy::standard(),
        )),
        ..CalcConfig::default()
    };
    let mut prepaid = 0;
    for x in &batch.deals {
        let plain = calculate_deal(x, &ind, &CalcConfig::default()).unwrap();
        assert_eq!(plain.summary.prepayment, 0.0);
        let with_policy = calculate_deal(x, &ind, &policy).unwrap();
        near(with_policy.summary.principal, x.outstanding_principal);
        if with_policy.summary.prepayment != 0.0 {
            prepaid += 1;
        }
    }
    assert!(prepaid > 10, "{prepaid}");
}

#[test]
fn configured_data_calculates_all_55_deals_and_conserves_principal() {
    let all = parse_deals(Path::new("data/prepayments_deals.csv")).unwrap();
    assert_eq!(all.len(), 55);
    assert_eq!(all.iter().filter(|x| x.prepayment.is_some()).count(), 20);
    let mut ind = IndicatorHistory::new();
    load_indicator_csv(&mut ind, "CBKEY1M", Path::new("data/cbkey1m.csv")).unwrap();
    let mut prepaid = 0;
    for x in &all {
        let result = calculate_deal(x, &ind, &CalcConfig::default()).unwrap();
        near(result.summary.principal, x.outstanding_principal);
        near(result.cashflows.last().unwrap().balance_after, 0.0);
        assert!(result
            .cashflows
            .iter()
            .all(|c| c.principal_cf.is_finite() && c.interest_cf.is_finite()));
        if result.summary.prepayment != 0.0 {
            prepaid += 1;
        }
    }
    assert!(prepaid > 10);
}

#[test]
fn invalid_rows_are_isolated_and_keep_the_deal_identifier() {
    let (cols, mut rows) = table("data/prepayments_deals.csv");
    let amount = cols
        .iter()
        .position(|c| c == "current_principal_amt")
        .unwrap();
    let id = rows[1][cols.iter().position(|c| c == "deal_id").unwrap()]
        .parse::<i64>()
        .unwrap();
    rows[1][amount] = "broken".into();
    let b = parse_deal_batch(&cols, &rows, None, 2).unwrap();
    assert_eq!(b.deals.len(), 54);
    assert_eq!(b.rejected.len(), 1);
    assert_eq!(b.rejected[0].deal_id, Some(id));
}

#[test]
fn missing_mode_unknown_model_and_excessive_rate_reject_only_their_rows() {
    let (cols, rows) = table("data/prepayments_deals.csv");
    let source = rows
        .iter()
        .find(|r| !r[cols.iter().position(|c| c == "prepayment_mode").unwrap()].is_empty())
        .unwrap();
    for (field, value) in [
        ("prepayment_mode", ""),
        ("behavior_model_cd", "UNKNOWN"),
        ("prepayment_rate_monthly", "0.03"),
    ] {
        let mut bad = source.clone();
        bad[cols.iter().position(|c| c == field).unwrap()] = value.into();
        let b = parse_deal_batch(&cols, &[rows[0].clone(), bad], None, 1).unwrap();
        assert_eq!(b.deals.len(), 1);
        assert_eq!(b.rejected.len(), 1);
    }
}

#[test]
fn json_model_list_can_supply_multiple_models_and_parameters() {
    let (mut cols, rows) = table("data/prepayments_deals.csv");
    let mut row = rows[0].clone();
    for field in ["behavior_model_cd", "prepayment_rate_monthly"] {
        row[cols.iter().position(|c| c == field).unwrap()] = String::new();
    }
    row[cols.iter().position(|c| c == "prepayment_mode").unwrap()] = "reduce_term".into();
    cols.push("prepayment_models".into());
    row.push(r#"[{"code":"CONSTANT","monthly_rate":0.005},{"code":"RATE_SENSITIVE","monthly_rate":0.005,"parameters":{"reference_rate":0.1,"sensitivity":0.01}}]"#.into());
    let b = parse_deal_batch(&cols, &[row], None, 1).unwrap();
    assert!(b.rejected.is_empty());
    assert_eq!(b.deals[0].prepayment.as_ref().unwrap().models.len(), 2);
}

#[test]
fn streaming_parser_continues_across_batches_and_rejects_duplicate_ids() {
    let (cols, rows) = table("data/prepayments_deals.csv");
    let mut csv = Vec::new();
    {
        let mut w = csv::WriterBuilder::new()
            .delimiter(b';')
            .from_writer(&mut csv);
        w.write_record(&cols).unwrap();
        for r in &rows[..3] {
            w.write_record(r).unwrap();
        }
        w.write_record(&rows[0]).unwrap();
        w.flush().unwrap();
    }
    let path = std::env::temp_dir().join(format!("cashflow-stream-{}.csv", std::process::id()));
    std::fs::write(&path, csv).unwrap();
    let (mut accepted, mut rejected) = (0, 0);
    for_each_deal_batch(&path, 2, |b| {
        accepted += b.deals.len();
        rejected += b.rejected.len();
        Ok(())
    })
    .unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(accepted, 3);
    assert_eq!(rejected, 1);
}

#[test]
fn control_csv_matches_independent_analytical_cashflows() {
    let deals = parse_deals(Path::new("data/control_deals.csv")).unwrap();
    let mut actual = Vec::new();
    for deal in &deals {
        actual.extend(
            calculate_deal(deal, &IndicatorHistory::new(), &CalcConfig::default())
                .unwrap()
                .cashflows,
        );
    }
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path("data/control_expected.csv")
        .unwrap();
    let expected: Vec<_> = reader.records().map(|r| r.unwrap()).collect();
    assert_eq!(actual.len(), expected.len());
    for (a, e) in actual.iter().zip(expected) {
        assert_eq!(a.deal_id, e[0].parse::<i64>().unwrap());
        assert_eq!(a.cashflow_date, d(&e[1]));
        assert_eq!(a.event_type.as_str(), &e[2]);
        near(a.principal_cf, e[3].parse().unwrap());
        near(a.interest_cf, e[4].parse().unwrap());
        near(a.balance_before, e[5].parse().unwrap());
        near(a.balance_after, e[6].parse().unwrap());
    }
}

#[test]
fn day_based_schedule_and_conflicting_subsidy_limits_warn_instead_of_rejecting() {
    let (columns, rows) = table("data/prepayments_deals.csv");
    let mut record = rows
        .into_iter()
        .find(|r| r[columns.iter().position(|c| c == "discriminator").unwrap()] == "SIMPLE")
        .unwrap();
    let mut set = |col: &str, value: &str| {
        record[columns.iter().position(|c| c == col).unwrap()] = value.into()
    };
    set("interest_payment_rule_start_dttm", "15.08.2022");
    set("interest_payment_rule_period_cd", "30D");
    set("interest_payment_rule_day_num", "29");
    set("sub_rate_type_cd", "FIXED");
    set("sub_interest_rate", "0.05");
    set("sub_floor_limit_interest_rate", "0.03");
    set("sub_cap_limit_interest_rate", "0.01");
    let parsed = parse_deal_batch(&columns, &[record], None, 1).unwrap();
    assert!(parsed.rejected.is_empty());
    let x = &parsed.deals[0];
    assert!(x.warnings.iter().any(|w| w.code == "daily_rule_day_reset"));
    assert!(x.warnings.iter().any(|w| w.code == "subsidy_limits_reset"));
    let sub = x.sub_rate_spec.as_ref().unwrap();
    assert!(sub.cap.is_none() && sub.floor.is_none());
}

#[test]
fn opening_float_rate_is_used_until_first_reset() {
    use cashflow::domain::model::RateType;
    use cashflow::domain::rates::RateEngine;
    let mut x = deal(cashflow::domain::model::Discriminator::Simple, 3);
    x.rate_spec.rate_type = RateType::Float;
    x.rate_spec.interest_rate = 0.01;
    x.rate_spec.indicator_rate = Some(0.08);
    x.rate_spec.opening_rate = Some((x.report_date, 0.12));
    x.rate_spec.repricing_dates = vec![d("2024-02-01")];
    let history = IndicatorHistory::new();
    let rate = RateEngine::new(&x, &history, x.day_count);
    near(
        rate.annual_rate_on(&x.rate_spec, d("2024-01-31")).unwrap(),
        0.12,
    );
    near(
        rate.annual_rate_on(&x.rate_spec, d("2024-02-01")).unwrap(),
        0.09,
    );
}
