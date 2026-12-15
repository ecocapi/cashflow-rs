mod common;
use cashflow::domain::cashflow::{build_cashflows, build_cashflows_with_models, CalcConfig};
use cashflow::domain::curves::{Compounding, CurvePoint, ZeroCurve};
use cashflow::domain::dates::{DateExt, Period, ScheduleRule};
use cashflow::domain::indicators::IndicatorHistory;
use cashflow::domain::model::{
    DatedRate, Discriminator, EventType, Lag, PrincipalPayment, RateType,
};
use cashflow::domain::prepayment::{
    calendar_months, ModelRegistry, ModelSpec, PrepaymentContext, PrepaymentMode, PrepaymentModel,
};
use cashflow::domain::validation::normalize_deal;
use cashflow::domain::valuation::{calculate_deal, discount_deal};
use common::*;

fn flows(x: &cashflow::Deal) -> Vec<cashflow::CashFlow> {
    build_cashflows(x, &IndicatorHistory::new(), &CalcConfig::default()).unwrap()
}

#[test]
fn prepayment_is_after_scheduled_principal_and_uses_current_balance() {
    let mut x = deal(Discriminator::Rgm, 4);
    prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
    let f = flows(&x);
    let day: Vec<_> = f
        .iter()
        .filter(|c| c.cashflow_date == d("2024-02-01"))
        .collect();
    assert_eq!(
        day.iter().map(|c| c.event_type).collect::<Vec<_>>(),
        vec![
            EventType::Interest,
            EventType::Principal,
            EventType::Prepayment
        ]
    );
    near(day[0].interest_cf, 1000.0 * 0.12 * 31.0 / 365.0);
    near(day[1].principal_cf, 250.0);
    near(day[2].principal_cf, 750.0 * 0.02);
    near(day[2].balance_after, 735.0);
    let next = f
        .iter()
        .find(|c| c.event_type == EventType::Prepayment && c.cashflow_date == d("2024-03-01"))
        .unwrap();
    near(next.principal_cf, (735.0 - 250.0) * 0.02);
    let interest = f
        .iter()
        .find(|c| c.event_type == EventType::Interest && c.cashflow_date == d("2024-03-01"))
        .unwrap();
    near(interest.interest_cf, 735.0 * 0.12 * 29.0 / 365.0);
}

#[test]
fn annuity_reduce_payment_keeps_term_and_reduces_next_payment() {
    let mut x = deal(Discriminator::Ann, 24);
    x.rate_spec.interest_rate = 0.0;
    prepay(&mut x, 0.02, PrepaymentMode::ReducePayment);
    let f = flows(&x);
    let p: Vec<_> = f
        .iter()
        .filter(|c| c.event_type == EventType::Principal)
        .collect();
    near(p[0].principal_cf, 1000.0 / 24.0);
    near(p[1].principal_cf, (1000.0 - 1000.0 / 24.0) * 0.98 / 23.0);
    assert_eq!(p.len(), 24);
    assert_eq!(p.last().unwrap().cashflow_date, x.maturity_date);
    near(f.iter().map(|c| c.principal_cf).sum(), 1000.0);
}

#[test]
fn annuity_reduce_term_preserves_payment_and_pays_off_early() {
    let mut x = deal(Discriminator::Ann, 120);
    x.rate_spec.interest_rate = 0.0;
    prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
    let f = flows(&x);
    let p: Vec<_> = f
        .iter()
        .filter(|c| c.event_type == EventType::Principal)
        .collect();
    assert!(p.len() < 120);
    assert!(p.last().unwrap().cashflow_date < x.maturity_date);
    for c in &p[..p.len() - 1] {
        near(c.principal_cf, 1000.0 / 120.0);
    }
    near(f.last().unwrap().balance_after, 0.0);
    near(f.iter().map(|c| c.principal_cf).sum(), 1000.0);
}

#[test]
fn zero_prepayment_is_identical_to_contractual_flows() {
    for kind in [
        Discriminator::Ann,
        Discriminator::Rgm,
        Discriminator::Simple,
    ] {
        let x = deal(kind, 12);
        let baseline = flows(&x);
        let mut y = x.clone();
        prepay(&mut y, 0.0, PrepaymentMode::ReducePayment);
        assert_eq!(baseline, flows(&y));
    }
}

#[test]
fn multiple_models_are_combined_before_applying_to_balance() {
    let mut x = deal(Discriminator::Rgm, 4);
    prepay(&mut x, 0.005, PrepaymentMode::ReduceTerm);
    x.prepayment.as_mut().unwrap().models.push(ModelSpec {
        code: "CONSTANT".into(),
        monthly_rate: 0.01,
        parameters: Default::default(),
    });
    let f = flows(&x);
    near(
        f.iter()
            .find(|c| c.event_type == EventType::Prepayment)
            .unwrap()
            .principal_cf,
        750.0 * 0.015,
    );
    x.prepayment.as_mut().unwrap().models[0].monthly_rate = 0.011;
    assert!(build_cashflows(&x, &IndicatorHistory::new(), &CalcConfig::default()).is_err());
}

#[test]
fn quarterly_rate_is_converted_from_monthly_rate() {
    let mut x = deal(Discriminator::Rgm, 6);
    for rule in [&mut x.principal_rule, &mut x.rate_spec.payment_rule] {
        *rule = Some(ScheduleRule {
            start_date: Some(d("2024-04-01")),
            period: Some(Period::Months(3)),
            day_num: None,
        });
    }
    prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
    let f = flows(&x);
    near(
        f.iter()
            .find(|c| c.event_type == EventType::Prepayment)
            .unwrap()
            .principal_cf,
        500.0 * (1.0 - 0.98_f64.powi(3)),
    );
}

struct ProductModel;
impl PrepaymentModel for ProductModel {
    fn monthly_rate(
        &self,
        deal: &cashflow::Deal,
        _spec: &ModelSpec,
        ctx: &PrepaymentContext,
    ) -> cashflow::Result<f64> {
        assert_eq!(deal.product.as_deref(), Some("mortgage"));
        assert!(ctx.balance_after_scheduled < deal.outstanding_principal);
        Ok(0.01)
    }
}
#[test]
fn custom_models_can_access_the_deal_and_context() {
    let mut x = deal(Discriminator::Rgm, 2);
    prepay(&mut x, 0.0, PrepaymentMode::ReduceTerm);
    x.prepayment.as_mut().unwrap().models[0].code = "CUSTOM".into();
    let mut registry = ModelRegistry::default();
    registry.register("CUSTOM", ProductModel);
    let f = build_cashflows_with_models(
        &x,
        &IndicatorHistory::new(),
        &CalcConfig::default(),
        &registry,
    )
    .unwrap();
    near(
        f.iter()
            .find(|c| c.event_type == EventType::Prepayment)
            .unwrap()
            .principal_cf,
        5.0,
    );
    assert!(build_cashflows(&x, &IndicatorHistory::new(), &CalcConfig::default()).is_err());
}

#[test]
fn rate_sensitive_model_uses_the_effective_rate_and_enforces_cap() {
    let mut x = deal(Discriminator::Rgm, 4);
    prepay(&mut x, 0.005, PrepaymentMode::ReduceTerm);
    let spec = &mut x.prepayment.as_mut().unwrap().models[0];
    spec.code = "RATE_SENSITIVE".into();
    spec.parameters.insert("reference_rate".into(), 0.10);
    spec.parameters.insert("sensitivity".into(), 0.25);
    near(
        flows(&x)
            .iter()
            .find(|c| c.event_type == EventType::Prepayment)
            .unwrap()
            .principal_cf,
        7.5,
    );
    x.rate_spec.interest_rate = 0.20;
    assert!(build_cashflows(&x, &IndicatorHistory::new(), &CalcConfig::default()).is_err());
}

#[test]
fn final_stub_removes_regular_date_before_amounts_are_calculated() {
    for kind in [Discriminator::Ann, Discriminator::Rgm] {
        let mut x = deal(kind, 12);
        x.report_date = d("2024-08-31");
        x.maturity_date = d("2024-12-17");
        x.accrued_interest = Some(0.0);
        x.principal_rule = Some(rule(d("2024-01-15")));
        x.rate_spec.payment_rule = x.principal_rule.clone();
        let f = flows(&x);
        assert!(!f.iter().any(|c| c.cashflow_date == d("2024-12-15")));
        let p: Vec<_> = f
            .iter()
            .filter(|c| c.event_type == EventType::Principal)
            .collect();
        assert_eq!(p.len(), 4);
        assert_eq!(p.last().unwrap().cashflow_date, d("2024-12-17"));
        if kind == Discriminator::Rgm {
            for c in p {
                near(c.principal_cf, 250.0);
            }
        }
    }
}

#[test]
fn daily_and_subsidy_schedules_also_remove_the_last_short_stub() {
    let mut x = deal(Discriminator::Rgm, 1);
    x.maturity_date = d("2024-01-23");
    x.principal_rule = Some(ScheduleRule {
        start_date: Some(d("2024-01-11")),
        period: Some(Period::Days(10)),
        day_num: None,
    });
    x.rate_spec.payment_rule = x.principal_rule.clone();
    x.sub_rate_spec = Some(rate(0.02, d("2024-01-21")));
    let f = flows(&x);
    assert!(!f.iter().any(|c| c.cashflow_date == d("2024-01-21")));
    assert!(f
        .iter()
        .any(|c| c.event_type == EventType::SubPayment && c.cashflow_date == x.maturity_date));
}

#[test]
fn explicit_irregular_dates_are_preserved_with_warning() {
    let mut x = deal(Discriminator::Rgm, 1);
    x.maturity_date = d("2024-01-17");
    x.principal_rule = None;
    x.principal_payments = vec![
        PrincipalPayment {
            date: d("2024-01-15"),
            amount: 400.0,
        },
        PrincipalPayment {
            date: x.maturity_date,
            amount: 600.0,
        },
    ];
    let y = normalize_deal(&x).unwrap();
    assert!(y.warnings.iter().any(|w| w.code == "explicit_close_dates"));
    assert!(flows(&y)
        .iter()
        .any(|c| c.event_type == EventType::Principal && c.cashflow_date == d("2024-01-15")));
}

#[test]
fn simultaneous_main_and_subsidy_events_remain_separate() {
    let mut x = deal(Discriminator::Rgm, 3);
    x.sub_rate_spec = Some(rate(0.03, d("2024-01-01")));
    x.rate_spec.rate_schedule = vec![DatedRate {
        date: d("2024-02-01"),
        rate: 0.14,
    }];
    x.sub_rate_spec.as_mut().unwrap().rate_schedule = vec![DatedRate {
        date: d("2024-02-01"),
        rate: 0.04,
    }];
    prepay(&mut x, 0.01, PrepaymentMode::ReduceTerm);
    let f = flows(&x);
    let day: Vec<_> = f
        .iter()
        .filter(|c| c.cashflow_date == d("2024-02-01"))
        .collect();
    assert_eq!(
        day.iter().map(|c| c.event_type).collect::<Vec<_>>(),
        vec![
            EventType::Interest,
            EventType::SubPayment,
            EventType::Principal,
            EventType::Prepayment,
            EventType::Repricing,
            EventType::SubRepricing
        ]
    );
    near(day[0].interest_cf, 1000.0 * 0.12 * 31.0 / 365.0);
    near(day[1].interest_cf, 1000.0 * 0.03 * 31.0 / 365.0);
    assert_eq!(EventType::SubPayment.as_str(), "sub_payment");
    assert_eq!(EventType::SubRepricing.as_str(), "sub_repricing");
}

#[test]
fn floating_repricing_splits_accrual_and_respects_lag_cap_and_floor() {
    let mut x = deal(Discriminator::Simple, 1);
    x.rate_spec.rate_type = RateType::Float;
    x.rate_spec.interest_rate = 0.01;
    x.rate_spec.indicator = Some("KEY".into());
    x.rate_spec.indicator_lag = Some(Lag::Days(-1));
    x.rate_spec.repricing_dates = vec![d("2024-01-01"), d("2024-01-16")];
    x.rate_spec.cap = Some(0.15);
    x.rate_spec.floor = Some(0.10);
    let mut ind = IndicatorHistory::new();
    ind.insert(
        "KEY",
        vec![(d("2023-12-31"), 0.05), (d("2024-01-15"), 0.30)],
    )
    .unwrap();
    // Future fixings use only values available at report date.
    let f = build_cashflows(&x, &ind, &CalcConfig::default()).unwrap();
    near(
        f.iter().map(|c| c.interest_cf).sum(),
        1000.0 * 0.10 * 31.0 / 365.0,
    );
    // An explicit future contractual rate applies independently from history.
    x.rate_spec.rate_schedule = vec![DatedRate {
        date: d("2024-01-16"),
        rate: 0.20,
    }];
    let f = build_cashflows(&x, &ind, &CalcConfig::default()).unwrap();
    near(
        f.iter().map(|c| c.interest_cf).sum(),
        1000.0 * (0.10 * 15.0 + 0.15 * 16.0) / 365.0,
    );
}

#[test]
fn negative_accrued_interest_is_reset_with_warning_and_zero_stays_zero() {
    let mut x = deal(Discriminator::Ann, 4);
    x.report_date = d("2024-01-16");
    x.accrued_interest = Some(-100.0);
    let corrected = calculate_deal(&x, &IndicatorHistory::new(), &CalcConfig::default()).unwrap();
    assert!(corrected
        .warnings
        .iter()
        .any(|w| w.code == "accrued_interest_reset"));
    assert!(corrected.cashflows.iter().all(|c| c.interest_cf >= 0.0));
    let mut absent = x.clone();
    absent.accrued_interest = None;
    assert_eq!(corrected.cashflows, flows(&absent));
    let mut zero = x;
    zero.accrued_interest = Some(0.0);
    assert_ne!(flows(&zero), flows(&absent));
}

#[test]
fn float_preserves_accrued_interest_regardless_of_spread_or_current_rate() {
    let mut x = deal(Discriminator::Simple, 1);
    x.deal_date = d("2023-12-03");
    x.report_date = d("2024-01-02");
    x.outstanding_principal = 36_500.0;
    x.start_principal = Some(x.outstanding_principal);
    x.accrued_interest = Some(-15.0);
    x.rate_spec.rate_type = RateType::Float;

    // Past accrual can stay negative after the coupon turns positive.
    for (spread, index, expected) in [(0.01, -0.02, -45.0), (-0.01, 0.0, -45.0), (0.01, 0.0, 15.0)]
    {
        x.rate_spec.interest_rate = spread;
        x.rate_spec.indicator_rate = Some(index);
        let result = calculate_deal(&x, &IndicatorHistory::new(), &CalcConfig::default()).unwrap();
        assert!(!result
            .warnings
            .iter()
            .any(|w| w.code == "accrued_interest_reset"));
        let payment = result
            .cashflows
            .iter()
            .find(|c| c.event_type == EventType::Interest)
            .unwrap();
        assert_eq!(payment.interest_period_start, x.report_date);
        near(payment.interest_cf, expected);
    }
}

#[test]
fn deposits_keep_their_negative_sign_and_repay_without_crossing_zero() {
    let mut x = deal(Discriminator::Ann, 12);
    x.outstanding_principal = -1000.0;
    x.start_principal = Some(-1000.0);
    x.accrued_interest = Some(-2.0);
    prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
    let y = normalize_deal(&x).unwrap();
    assert!(!y
        .warnings
        .iter()
        .any(|w| w.code == "accrued_interest_reset"));
    let f = flows(&x);
    assert!(f
        .iter()
        .all(|c| c.principal_cf <= 0.0 && c.interest_cf <= 0.0 && c.balance_after <= 0.0));
    near(f.iter().map(|c| c.principal_cf).sum(), -1000.0);
    near(f.last().unwrap().balance_after, 0.0);
}

#[test]
fn summary_and_discounting_include_each_component_once() {
    let mut x = deal(Discriminator::Rgm, 4);
    prepay(&mut x, 0.01, PrepaymentMode::ReducePayment);
    x.sub_rate_spec = Some(rate(0.03, d("2024-01-01")));
    let result = calculate_deal(&x, &IndicatorHistory::new(), &CalcConfig::default()).unwrap();
    let s = &result.summary;
    near(s.principal, s.scheduled_principal + s.prepayment);
    near(s.interest, s.main_interest + s.subsidy);
    near(s.total_cf, s.principal + s.interest);
    assert!(s.prepayment > 0.0 && s.subsidy > 0.0);
    let curve = ZeroCurve::new_named(
        "API",
        x.report_date,
        "RUB",
        "BASE",
        vec![CurvePoint {
            tenor_days: 1,
            zero_rate: 0.08,
        }],
        Compounding::Continuous,
    )
    .unwrap();
    let valued = discount_deal(&x, &result, &curve).unwrap();
    let independent: f64 = result
        .cashflows
        .iter()
        .map(|c| {
            c.total() * (-0.08 * x.report_date.days_until(c.cashflow_date) as f64 / 365.0).exp()
        })
        .sum();
    near(valued.summary.npv, independent);
    near(
        valued.summary.npv,
        valued.summary.pv_principal + valued.summary.pv_interest,
    );
}

#[test]
fn invalid_numbers_and_limits_fail_the_deal() {
    let baseline = deal(Discriminator::Ann, 3);
    for mutate in [0, 1, 2, 3] {
        let mut x = baseline.clone();
        match mutate {
            0 => x.accrued_interest = Some(f64::NAN),
            1 => x.rate_spec.cap = Some(f64::INFINITY),
            2 => {
                x.rate_spec.cap = Some(0.05);
                x.rate_spec.floor = Some(0.10)
            }
            _ => x.sub_rate_spec = Some(rate(f64::NAN, d("2024-02-01"))),
        }
        assert!(build_cashflows(&x, &IndicatorHistory::new(), &CalcConfig::default()).is_err());
    }
}

#[test]
fn malformed_unicode_and_extreme_periods_are_errors_not_panics() {
    for s in ["", "1月", "0M", "4000000000M", "366001D"] {
        assert!(Period::parse(s).is_err());
    }
    for s in ["", "1月", "2147483647M", "-2147483648D"] {
        assert!(Lag::parse(s).is_err());
    }
}

#[test]
fn calendar_terms_cover_one_month_and_thirty_years() {
    near(calendar_months(d("2024-01-31"), d("2024-02-29")), 1.0);
    for kind in [
        Discriminator::Ann,
        Discriminator::Rgm,
        Discriminator::Simple,
    ] {
        for months in 1..=360 {
            let x = deal(kind, months);
            let f = flows(&x);
            assert_eq!(f.last().unwrap().cashflow_date, x.maturity_date);
            near(f.iter().map(|c| c.principal_cf).sum(), 1000.0);
        }
    }
}

#[test]
fn report_after_the_suppressed_date_accrues_from_the_actual_previous_payment() {
    let mut x = deal(Discriminator::Rgm, 12);
    x.report_date = d("2024-12-16");
    x.maturity_date = d("2024-12-17");
    x.accrued_interest = None;
    x.principal_rule = Some(rule(d("2024-01-15")));
    x.rate_spec.payment_rule = x.principal_rule.clone();
    let f = flows(&x);
    let interest = f
        .iter()
        .find(|f| f.event_type == EventType::Interest)
        .unwrap();
    assert_eq!(interest.interest_period_start, d("2024-11-15"));
    near(interest.interest_cf, 1000.0 * 0.12 * 32.0 / 365.0);
}

#[test]
fn zero_principal_does_not_discard_unpaid_interest() {
    let mut x = deal(Discriminator::Simple, 2);
    x.outstanding_principal = 0.0;
    x.accrued_interest = Some(7.0);
    x.principal_payments = vec![PrincipalPayment {
        date: d("2024-01-01"),
        amount: 0.0,
    }];
    let f = flows(&x);
    assert_eq!(f.len(), 1);
    near(f[0].interest_cf, 7.0);
    near(f[0].principal_cf, 0.0);
}

#[test]
fn explicit_amounts_scale_proportionally_in_reduce_payment_mode() {
    let mut x = deal(Discriminator::Rgm, 3);
    x.principal_payments = vec![
        PrincipalPayment {
            date: d("2024-02-01"),
            amount: 200.0,
        },
        PrincipalPayment {
            date: d("2024-03-01"),
            amount: 300.0,
        },
        PrincipalPayment {
            date: d("2024-04-01"),
            amount: 500.0,
        },
    ];
    prepay(&mut x, 0.02, PrepaymentMode::ReducePayment);
    let f = flows(&x);
    let p: Vec<_> = f
        .iter()
        .filter(|c| c.event_type == EventType::Principal)
        .collect();
    near(p[0].principal_cf, 200.0);
    near(p[1].principal_cf, 300.0 * 0.98);
    assert_eq!(p[2].cashflow_date, x.maturity_date);
    near(f.iter().map(|c| c.principal_cf).sum(), 1000.0);
}

#[test]
fn annuity_repricing_updates_the_next_instalment_and_splits_interest() {
    let mut x = deal(Discriminator::Ann, 6);
    x.rate_spec.rate_schedule = vec![DatedRate {
        date: d("2024-03-15"),
        rate: 0.24,
    }];
    let f = flows(&x);
    let balance = f
        .iter()
        .find(|c| c.event_type == EventType::Principal && c.cashflow_date == d("2024-03-01"))
        .unwrap()
        .balance_after;
    let principal = f
        .iter()
        .find(|c| c.event_type == EventType::Principal && c.cashflow_date == d("2024-04-01"))
        .unwrap()
        .principal_cf;
    let interest = f
        .iter()
        .find(|c| c.event_type == EventType::Interest && c.cashflow_date == d("2024-04-01"))
        .unwrap()
        .interest_cf;
    let payment = balance * 0.02 / (1.0 - 1.02_f64.powi(-4));
    near(interest, balance * (0.12 * 14.0 + 0.24 * 17.0) / 365.0);
    near(principal + interest, payment);
}

#[test]
fn february_clipping_keeps_a_monthly_prepayment_at_exactly_one_month() {
    for (start, day, end) in [
        ("2024-01-31", 31, "2024-04-30"),
        ("2024-01-30", 30, "2024-04-30"),
        ("2024-01-31", -1, "2024-04-30"),
    ] {
        let mut x = deal(Discriminator::Rgm, 3);
        x.deal_date = d(start);
        x.report_date = d(start);
        x.maturity_date = d(end);
        let rule = ScheduleRule {
            start_date: Some(d(start)),
            period: Some(Period::Months(1)),
            day_num: Some(day),
        };
        x.principal_rule = Some(rule.clone());
        x.rate_spec.payment_rule = Some(rule);
        prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
        for c in flows(&x)
            .iter()
            .filter(|c| c.event_type == EventType::Prepayment)
        {
            near(c.principal_cf, c.balance_before * 0.02);
        }
    }
}

#[test]
fn early_payoff_settles_subsidy_accrued_before_its_regular_payment_date() {
    let mut x = deal(Discriminator::Rgm, 23);
    x.rate_spec.interest_rate = 0.0;
    prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
    let mut sub = rate(0.03, d("2024-01-01"));
    sub.payment_rule.as_mut().unwrap().period = Some(Period::Months(12));
    x.sub_rate_spec = Some(sub);
    let f = flows(&x);
    let last = f.last().unwrap().cashflow_date;
    assert!(last < x.maturity_date);
    assert!(f
        .iter()
        .any(|c| c.event_type == EventType::SubPayment && c.cashflow_date == last));
    assert!(!f.iter().any(|c| c.cashflow_date > last));
}

#[test]
fn oversized_explicit_payments_are_capped_with_a_warning() {
    let mut x = deal(Discriminator::Simple, 3);
    x.principal_payments = vec![PrincipalPayment {
        date: d("2024-02-01"),
        amount: 2000.0,
    }];
    let result = calculate_deal(&x, &IndicatorHistory::new(), &CalcConfig::default()).unwrap();
    assert!(result.warnings.iter().any(|w| w.code == "principal_capped"));
    near(result.summary.principal, 1000.0);
}

#[test]
fn final_stub_comparison_restores_the_contractual_day_after_february() {
    let rule = ScheduleRule {
        start_date: Some(d("2024-01-30")),
        period: Some(Period::Months(1)),
        day_num: Some(30),
    };
    assert_eq!(
        rule.schedule(d("2024-01-31"), d("2024-03-29"), true)
            .unwrap(),
        vec![d("2024-03-29")]
    );
}

#[test]
fn simple_ignores_prepayment_without_changing_explicit_principal_payments() {
    let mut x = deal(Discriminator::Simple, 3);
    x.principal_payments = vec![
        PrincipalPayment {
            date: d("2024-02-01"),
            amount: 200.0,
        },
        PrincipalPayment {
            date: d("2024-03-01"),
            amount: 300.0,
        },
    ];
    let without_prepayment = flows(&x);
    prepay(&mut x, 0.02, PrepaymentMode::ReduceTerm);
    let result = calculate_deal(&x, &IndicatorHistory::new(), &CalcConfig::default()).unwrap();
    assert_eq!(result.cashflows, without_prepayment);
    assert_eq!(result.summary.prepayment, 0.0);
    assert!(result
        .warnings
        .iter()
        .any(|w| w.code == "simple_prepayment_ignored"));
}

#[test]
fn explicit_final_stub_flag_keeps_the_last_regular_installment() {
    let mut x = deal(Discriminator::Rgm, 3);
    x.maturity_date = d("2024-03-15");
    assert!(!flows(&x).iter().any(|f| f.cashflow_date == d("2024-03-01")));
    x.merge_final_stub = false;
    assert!(flows(&x).iter().any(|f| f.cashflow_date == d("2024-03-01")));
}

#[test]
fn capitalized_interest_changes_the_next_period_balance_and_reconciles_at_close() {
    let mut x = deal(Discriminator::Simple, 3);
    x.capitalize_interest = true;
    x.rate_spec.interest_rate = 0.12;
    let f = flows(&x);
    let feb: Vec<_> = f
        .iter()
        .filter(|f| f.cashflow_date == d("2024-02-01"))
        .collect();
    assert_eq!(feb.len(), 2);
    assert_eq!(feb[0].event_type, EventType::Interest);
    assert_eq!(feb[1].event_type, EventType::Principal);
    near(feb[0].interest_cf, -feb[1].principal_cf);
    let march_interest = f
        .iter()
        .find(|f| f.cashflow_date == d("2024-03-01") && f.event_type == EventType::Interest)
        .unwrap();
    near(march_interest.balance_before, feb[1].balance_after);
    near(
        f.iter().map(|f| f.principal_cf).sum(),
        x.outstanding_principal,
    );
    near(f.last().unwrap().balance_after, 0.0);
}
