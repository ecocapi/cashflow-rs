use crate::domain::dates::Period;
use crate::domain::error::{bail, Result};
use crate::domain::model::{CalculationWarning, Deal, Discriminator, RateSpec, RateType};

pub(crate) fn simple_prepayment_warning() -> CalculationWarning {
    CalculationWarning {
        code: "simple_prepayment_ignored".into(),
        field: "prepayment".into(),
        message: "SIMPLE does not support behavioral prepayment in this sprint; settings ignored"
            .into(),
    }
}

pub fn normalize_deal(deal: &Deal) -> Result<Deal> {
    let mut deal = deal.clone();
    if deal.deal_date > deal.report_date {
        bail!("deal_date is after report_date");
    }
    if deal.maturity_date <= deal.report_date {
        bail!("maturity_date must be after report_date");
    }
    if deal.currency.trim().is_empty() {
        bail!("currency_id is empty");
    }
    finite("current_principal_amt", deal.outstanding_principal)?;
    for (name, value) in [
        ("start_principal_amt", deal.start_principal),
        ("accrued_interest", deal.accrued_interest),
    ] {
        if let Some(value) = value {
            finite(name, value)?;
        }
    }
    for (field, rule) in [
        ("regular_payment_rule_day_num", &mut deal.principal_rule),
        (
            "interest_payment_rule_day_num",
            &mut deal.rate_spec.payment_rule,
        ),
        ("repricing_rule_day_num", &mut deal.rate_spec.repricing_rule),
    ] {
        normalize_daily_rule(rule, field, &mut deal.warnings);
    }
    if let Some(sub) = &mut deal.sub_rate_spec {
        normalize_daily_rule(
            &mut sub.payment_rule,
            "sub_payment_rule_day_num",
            &mut deal.warnings,
        );
        normalize_daily_rule(
            &mut sub.repricing_rule,
            "sub_repricing_rule_day_num",
            &mut deal.warnings,
        );
        if matches!((sub.floor, sub.cap), (Some(f), Some(c)) if f.is_finite() && c.is_finite() && f > c)
        {
            deal.warnings.push(CalculationWarning {
                code: "subsidy_limits_reset".into(),
                field: "sub_floor_limit_interest_rate,sub_cap_limit_interest_rate".into(),
                message: format!(
                    "contradictory subsidy limits: floor {:?}, cap {:?}; both replaced with null",
                    sub.floor, sub.cap
                ),
            });
            sub.floor = None;
            sub.cap = None;
        }
    }
    if deal.capitalize_interest && deal.discriminator != Discriminator::Simple {
        bail!("interest capitalization requires a SIMPLE deal; annuity and regular amortization with capitalization are not supported");
    }
    validate_rate(&deal.rate_spec)?;
    if let Some(sub) = &deal.sub_rate_spec {
        validate_rate(sub)?;
    }
    if let Some(rule) = &deal.principal_rule {
        validate_rule(rule)?;
    }
    for p in &deal.principal_payments {
        finite("principal_payment", p.amount)?;
        if p.date > deal.maturity_date {
            bail!("principal payment is after maturity");
        }
        if p.amount * deal.outstanding_principal.signum() < 0.0 {
            bail!("principal payment has opposite sign to balance");
        }
    }
    if deal
        .interest_payment_dates
        .iter()
        .any(|d| *d > deal.maturity_date)
    {
        bail!("interest payment is after maturity");
    }
    if deal.discriminator == Discriminator::Simple
        && (deal.behavior_model.is_some() || deal.prepayment.is_some())
    {
        deal.warnings.push(simple_prepayment_warning());
        deal.behavior_model = None;
        deal.prepayment = None;
    }
    // A behaviour model without `prepayment_*` settings is resolved at calculation time by
    // the request's prepayment policy (`CalcConfig::prepayment`); without a policy, or for a
    // model the policy does not know, the deal keeps its contractual schedule.
    // For FLOAT, neither the spread nor today's coupon determines the sign of past accruals.
    if deal.rate_spec.rate_type == RateType::Fixed
        && deal.rate_spec.interest_rate >= 0.0
        && deal
            .accrued_interest
            .is_some_and(|a| a * deal.outstanding_principal < 0.0)
    {
        deal.warnings.push(CalculationWarning {
            code: "accrued_interest_reset".into(),
            field: "accrued_interest".into(),
            message: format!(
                "invalid accrued_interest {:?} replaced with null and recalculated",
                deal.accrued_interest
            ),
        });
        deal.accrued_interest = None;
    }
    let requested: f64 = deal
        .principal_payments
        .iter()
        .filter(|p| p.date > deal.report_date)
        .map(|p| p.amount.abs())
        .sum();
    if requested > deal.outstanding_principal.abs() + 1e-6 {
        deal.warnings.push(CalculationWarning {
            code: "principal_capped".into(), field: "principal_payment".into(),
            message: "explicit principal payments exceed the balance; payments are capped at the remaining debt".into(),
        });
    }
    if deal
        .principal_rule
        .as_ref()
        .and_then(|r| r.period)
        .is_none()
    {
        let mut dates: Vec<_> = deal
            .principal_payments
            .iter()
            .filter(|p| p.date > deal.report_date)
            .map(|p| p.date)
            .collect();
        dates.push(deal.maturity_date);
        dates.sort();
        dates.dedup();
        warn_close(&mut deal.warnings, &dates, "principal_payment");
    }
    if !deal.interest_payment_dates.is_empty() {
        let mut dates = deal.interest_payment_dates.clone();
        dates.push(deal.maturity_date);
        dates.sort();
        dates.dedup();
        warn_close(&mut deal.warnings, &dates, "interest_payment");
    }
    let mut unique = Vec::new();
    deal.warnings.retain(|w| {
        if unique.contains(w) {
            false
        } else {
            unique.push(w.clone());
            true
        }
    });
    Ok(deal)
}

fn warn_close(
    warnings: &mut Vec<CalculationWarning>,
    dates: &[crate::domain::dates::Date],
    field: &str,
) {
    use crate::domain::dates::DateExt;
    if dates.len() >= 2 && dates[dates.len() - 2].add_months(1) > dates[dates.len() - 1] {
        warnings.push(CalculationWarning { code: "explicit_close_dates".into(), field: field.into(), message: "close final explicit dates are retained because the contractual irregular schedule is authoritative".into() });
    }
}

fn finite(name: &str, value: f64) -> Result<()> {
    if !value.is_finite() {
        bail!("{name} must be finite");
    }
    Ok(())
}

fn normalize_daily_rule(
    rule: &mut Option<crate::domain::dates::ScheduleRule>,
    field: &str,
    warnings: &mut Vec<CalculationWarning>,
) {
    if let Some(rule) = rule {
        if matches!(rule.period, Some(Period::Days(_))) {
            if let Some(day) = rule.day_num.take() {
                warnings.push(CalculationWarning {
                    code: "daily_rule_day_reset".into(),
                    field: field.into(),
                    message: format!("day_num {day} replaced with null; day periods use the start date as their anchor"),
                });
            }
        }
    }
}

fn validate_rule(rule: &crate::domain::dates::ScheduleRule) -> Result<()> {
    if matches!(rule.period, Some(Period::Months(n)) if n>12_000)
        || matches!(rule.period, Some(Period::Days(n)) if n>366_000)
    {
        bail!("schedule period is too large");
    }
    if matches!(rule.period, Some(Period::Months(0) | Period::Days(0))) {
        bail!("schedule period must be positive");
    }
    if matches!(rule.period, Some(Period::Months(_) | Period::Days(_))) && rule.start_date.is_none()
    {
        bail!("schedule start date is required");
    }
    if rule
        .day_num
        .is_some_and(|d| d != -1 && !(1..=31).contains(&d))
    {
        bail!("invalid schedule day number");
    }
    Ok(())
}

fn validate_rate(spec: &RateSpec) -> Result<()> {
    finite("interest_rate", spec.interest_rate)?;
    for (name, value) in [
        ("cap", spec.cap),
        ("floor", spec.floor),
        ("coefficient", spec.coefficient),
        ("indicator_rate", spec.indicator_rate),
        ("opening_rate", spec.opening_rate.map(|(_, rate)| rate)),
    ] {
        if let Some(value) = value {
            finite(name, value)?;
        }
    }
    if matches!((spec.floor,spec.cap),(Some(f),Some(c)) if f > c) {
        bail!("floor exceeds cap");
    }
    if spec.rate_type == RateType::Float
        && spec.indicator.is_none()
        && spec.indicator_rate.is_none()
    {
        bail!("FLOAT rate has neither an indicator nor base_indicator_rate");
    }
    for r in spec.rate_schedule.iter().chain(&spec.fixed_rate_schedule) {
        finite("scheduled_rate", r.rate)?;
    }
    for rule in [&spec.payment_rule, &spec.repricing_rule]
        .into_iter()
        .flatten()
    {
        validate_rule(rule)?;
    }
    Ok(())
}
