mod common;

use cashflow::domain::indicators::{IndicatorHistory, IndicatorSource};
use cashflow::domain::model::{DatedRate, Discriminator, EventType, Lag, RateType};
use cashflow::domain::rates::RateEngine;
use cashflow::{build_cashflows, CalcConfig};
use common::*;

#[test]
fn forecast_uses_only_the_matching_snapshot_and_effective_points() {
    let mut h = IndicatorHistory::new();
    let report = d("2024-01-15");
    h.insert("K", vec![(d("2024-01-01"), 0.05), (d("2024-01-27"), 0.99)])
        .unwrap();
    h.insert_forecast(
        "K",
        report,
        vec![(d("2024-02-01"), 0.04), (d("2024-01-20"), 0.06)],
    )
    .unwrap();
    h.insert_forecast("K", d("2024-01-16"), vec![(d("2024-01-20"), 0.07)])
        .unwrap();
    for (date, expected) in [
        ("2024-01-10", 0.05),
        ("2024-01-15", 0.05),
        ("2024-01-19", 0.05),
        ("2024-01-20", 0.06),
        ("2024-01-31", 0.06),
        ("2024-02-20", 0.04),
    ] {
        near(h.rate("K", d(date), report).unwrap(), expected);
    }
    near(h.rate("K", d("2024-02-20"), d("2024-01-16")).unwrap(), 0.07);
    near(h.rate("K", d("2024-02-20"), d("2024-01-17")).unwrap(), 0.05);
    near(h.value_on("K", d("2024-01-27")).unwrap(), 0.99);
}

#[test]
fn invalid_forecasts_are_rejected() {
    let mut h = IndicatorHistory::new();
    let report = d("2024-01-01");
    let date = d("2024-02-01");
    for points in [
        vec![],
        vec![(report, 0.05)],
        vec![(d("2023-12-31"), 0.05)],
        vec![(date, 0.01), (date, 0.02)],
        vec![(date, f64::NAN)],
    ] {
        assert!(h.insert_forecast("K", report, points).is_err());
    }
}

#[test]
fn first_payment_uses_historical_reset_current_coupon_and_lagged_forecast() {
    let mut x = deal(Discriminator::Simple, 1);
    x.report_date = d("2024-01-15");
    x.accrued_interest = None;
    x.rate_spec.rate_type = RateType::Float;
    x.rate_spec.indicator = Some("K".into());
    x.rate_spec.interest_rate = 0.01;
    x.rate_spec.coefficient = Some(0.5);
    x.rate_spec.indicator_lag = Some(Lag::Days(-2));
    x.rate_spec.opening_rate = Some((x.report_date, 0.10));
    x.rate_spec.repricing_dates = vec![d("2024-01-05"), x.report_date, d("2024-01-22")];
    let mut h = IndicatorHistory::new();
    h.insert("K", vec![(d("2023-12-01"), 0.05), (d("2024-01-03"), 0.07)])
        .unwrap();
    h.insert_forecast(
        "K",
        x.report_date,
        vec![(d("2024-01-20"), 0.06), (d("2024-01-21"), 0.20)],
    )
    .unwrap();
    let interest = |deal: &cashflow::Deal| {
        build_cashflows(deal, &h, &CalcConfig::default())
            .unwrap()
            .into_iter()
            .find(|f| f.event_type == EventType::Interest)
            .unwrap()
            .interest_cf
    };
    near(
        interest(&x),
        1000.0 * (4.0 * 0.035 + 10.0 * 0.045 + 7.0 * 0.10 + 10.0 * 0.04) / 365.0,
    );
    x.accrued_interest = Some(1.25);
    near(
        interest(&x),
        1.25 + 1000.0 * (7.0 * 0.10 + 10.0 * 0.04) / 365.0,
    );
}

#[test]
fn current_coupon_still_covers_unpaid_days_in_the_same_reset_interval() {
    let mut x = deal(Discriminator::Simple, 1);
    x.report_date = d("2024-01-15");
    x.rate_spec.rate_type = RateType::Float;
    x.rate_spec.indicator = Some("K".into());
    x.rate_spec.opening_rate = Some((x.report_date, 0.10));
    x.rate_spec.repricing_dates = vec![d("2024-01-05")];
    let h = IndicatorHistory::new();
    let engine = RateEngine::new(&x, &h, x.day_count);
    assert!(engine
        .annual_rate_on(&x.rate_spec, d("2024-01-04"))
        .is_err());
    near(
        engine
            .annual_rate_on(&x.rate_spec, d("2024-01-05"))
            .unwrap(),
        0.10,
    );
    near(
        engine
            .annual_rate_on(&x.rate_spec, d("2024-01-16"))
            .unwrap(),
        0.10,
    );
}

#[test]
fn historical_fixing_and_contractual_rates_take_precedence_over_forecast() {
    let mut x = deal(Discriminator::Simple, 2);
    x.rate_spec.rate_type = RateType::Float;
    x.rate_spec.interest_rate = 0.01;
    x.rate_spec.indicator = Some("K".into());
    x.rate_spec.indicator_lag = Some(Lag::Days(-5));
    x.rate_spec.repricing_dates = vec![d("2024-01-04"), d("2024-01-16"), d("2024-02-10")];
    x.rate_spec.rate_schedule.push(DatedRate {
        date: d("2024-01-16"),
        rate: 0.08,
    });
    x.rate_spec.cap = Some(0.12);
    let mut h = IndicatorHistory::new();
    h.insert("K", vec![(d("2023-12-15"), 0.05), (x.report_date, 0.07)])
        .unwrap();
    h.insert_forecast("K", x.report_date, vec![(d("2024-01-02"), 0.25)])
        .unwrap();
    let engine = RateEngine::new(&x, &h, x.day_count);
    for (day, expected) in [
        ("2024-01-04", 0.06),
        ("2024-01-16", 0.08),
        ("2024-02-10", 0.12),
    ] {
        near(
            engine.annual_rate_on(&x.rate_spec, d(day)).unwrap(),
            expected,
        );
    }
}

#[test]
fn subsidy_resets_do_not_trigger_main_forecast() {
    let mut x = deal(Discriminator::Simple, 1);
    x.rate_spec.rate_type = RateType::Float;
    x.rate_spec.indicator = Some("K".into());
    x.rate_spec.interest_rate = 0.01;
    let mut sub = x.rate_spec.clone();
    sub.payment_rule = Some(rule(x.deal_date));
    sub.repricing_dates = vec![d("2024-01-16")];
    x.sub_rate_spec = Some(sub);
    let mut h = IndicatorHistory::new();
    h.insert("K", vec![(x.report_date, 0.05)]).unwrap();
    h.insert_forecast("K", x.report_date, vec![(d("2024-01-16"), 0.09)])
        .unwrap();
    let flows = build_cashflows(&x, &h, &CalcConfig::default()).unwrap();
    let amount = |kind| {
        flows
            .iter()
            .find(|f| f.event_type == kind)
            .unwrap()
            .interest_cf
    };
    near(amount(EventType::Interest), 1000.0 * 0.06 * 31.0 / 365.0);
    near(
        amount(EventType::SubPayment),
        1000.0 * (0.06 * 15.0 + 0.10 * 16.0) / 365.0,
    );
}
