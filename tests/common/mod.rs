#![allow(dead_code)]
use cashflow::domain::dates::{Date, DateExt, DayCount, Period, ScheduleRule};
use cashflow::domain::model::{Deal, Discriminator, RateSpec, RateType};
use cashflow::domain::prepayment::{ModelSpec, PrepaymentConfig, PrepaymentMode};

pub fn d(s: &str) -> Date {
    Date::parse_from_str(s, "%Y-%m-%d").unwrap()
}
pub fn rule(start: Date) -> ScheduleRule {
    ScheduleRule {
        start_date: Some(start),
        period: Some(Period::Months(1)),
        day_num: None,
    }
}
pub fn rate(value: f64, start: Date) -> RateSpec {
    RateSpec {
        rate_type: RateType::Fixed,
        interest_rate: value,
        indicator: None,
        indicator_rate: None,
        payment_rule: Some(rule(start)),
        repricing_rule: None,
        repricing_dates: vec![],
        rate_schedule: vec![],
        fixed_rate_schedule: vec![],
        cap: None,
        floor: None,
        coefficient: None,
        indicator_lag: None,
        first_repricing_event: None,
        opening_rate: None,
    }
}
pub fn deal(kind: Discriminator, months: i32) -> Deal {
    let start = d("2024-01-01");
    Deal {
        deal_id: 1,
        deal_date: start,
        report_date: start,
        maturity_date: start.add_months(months),
        currency: "RUB".into(),
        discriminator: kind,
        start_principal: Some(1000.0),
        outstanding_principal: 1000.0,
        accrued_interest: Some(0.0),
        day_count: DayCount::Act365,
        rate_spec: rate(0.12, start.add_months(1)),
        sub_rate_spec: None,
        principal_rule: Some(rule(start.add_months(1))),
        interest_payment_dates: vec![],
        principal_payments: vec![],
        product: Some("mortgage".into()),
        behavior_model: None,
        prepayment: None,
        merge_final_stub: true,
        capitalize_interest: false,
        warnings: vec![],
    }
}
pub fn prepay(deal: &mut Deal, value: f64, mode: PrepaymentMode) {
    deal.behavior_model = Some("CONSTANT".into());
    deal.prepayment = Some(PrepaymentConfig {
        mode,
        models: vec![ModelSpec {
            code: "CONSTANT".into(),
            monthly_rate: value,
            parameters: Default::default(),
        }],
    });
}
pub fn near(a: f64, b: f64) {
    assert!(
        (a - b).abs() < 1e-8 * a.abs().max(b.abs()).max(1.0),
        "{a} != {b}"
    );
}
