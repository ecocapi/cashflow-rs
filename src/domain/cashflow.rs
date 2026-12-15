use crate::domain::dates::{Date, DateExt, DayCount, Period, ScheduleRule};
use crate::domain::error::Result;
use crate::domain::indicators::IndicatorSource;
use crate::domain::model::{CashFlow, Deal, EventType, RateSpec};
use crate::domain::prepayment::{
    ModelRegistry, PrepaymentConfig, PrepaymentContext, PrepaymentPolicy, DEFAULT_MODELS,
};
use crate::domain::principal::PrincipalPlan;
use crate::domain::rates::RateEngine;
use crate::domain::validation::normalize_deal;
use std::sync::Arc;

const CF_EPS: f64 = 1e-9;

#[derive(Clone, Debug, Default)]
pub struct CalcConfig {
    pub act_act_as_365: bool,
    /// Behavioural prepayment by `behavior_model_cd` for deals that carry no prepayment
    /// settings of their own (`prepayment_*` columns). `None`: such deals keep their
    /// contractual schedule.
    pub prepayment: Option<Arc<PrepaymentPolicy>>,
}

impl CalcConfig {
    /// Annual CPR the policy applies to `deal`, if any (deals with their own prepayment
    /// settings are not affected by the policy).
    pub fn cpr(&self, deal: &Deal) -> Option<f64> {
        if deal.prepayment.is_some() {
            return None;
        }
        self.prepayment.as_ref().and_then(|p| p.cpr(deal))
    }

    /// Prepayment settings used for `deal`: its own, else the policy's for its model code.
    pub fn prepayment_for(&self, deal: &Deal) -> Option<PrepaymentConfig> {
        deal.prepayment
            .clone()
            .or_else(|| self.cpr(deal).map(PrepaymentPolicy::config_for_cpr))
    }

    pub fn day_count(&self, deal: &Deal) -> DayCount {
        match deal.day_count {
            DayCount::ActActIsda if self.act_act_as_365 => DayCount::Act365,
            dc => dc,
        }
    }
}

fn has_period(rule: &Option<crate::domain::dates::ScheduleRule>) -> bool {
    matches!(
        rule.as_ref().and_then(|r| r.period),
        Some(Period::Months(_)) | Some(Period::Days(_)) | Some(Period::EndDate)
    )
}

pub(crate) fn last_payment_on_report(deal: &Deal, rule: &ScheduleRule) -> Option<Date> {
    rule.payment_dates(
        deal.deal_date.add_days(-1),
        deal.maturity_date,
        true,
        deal.merge_final_stub,
    )
    .ok()?
    .into_iter()
    .filter(|d| *d <= deal.report_date)
    .max()
}

fn previous_principal_date(deal: &Deal) -> Option<Date> {
    let explicit = deal
        .principal_payments
        .iter()
        .map(|p| p.date)
        .filter(|d| *d <= deal.report_date)
        .max();
    explicit.or_else(|| {
        deal.principal_rule
            .as_ref()
            .and_then(|r| last_payment_on_report(deal, r))
    })
}

pub fn main_accrual_start(deal: &Deal) -> Date {
    let report = deal.report_date;
    let prev = if !deal.interest_payment_dates.is_empty() {
        return deal
            .interest_payment_dates
            .iter()
            .copied()
            .filter(|d| *d <= report)
            .max()
            .map(|d| d.max(deal.deal_date))
            .unwrap_or(report.max(deal.deal_date));
    } else if has_period(&deal.rate_spec.payment_rule) {
        deal.rate_spec.payment_rule.as_ref().and_then(|r| {
            if deal.capitalize_interest {
                // The reported balance already includes capitalization on past dates.
                if r.period == Some(Period::EndDate) {
                    None
                } else {
                    r.dates_between(deal.deal_date.add_days(-1), report)
                        .ok()?
                        .pop()
                }
            } else {
                last_payment_on_report(deal, r)
            }
        })
    } else {
        previous_principal_date(deal)
    };
    prev.map(|d| d.max(deal.deal_date))
        .unwrap_or(deal.deal_date)
}

pub fn sub_accrual_start(deal: &Deal, sub: &RateSpec) -> Date {
    let report = deal.report_date;
    let rule_start = sub.payment_rule.as_ref().and_then(|r| r.start_date);
    if let Some(s) = rule_start {
        if s > report {
            return s;
        }
    }
    let prev = if has_period(&sub.payment_rule) {
        sub.payment_rule
            .as_ref()
            .and_then(|r| last_payment_on_report(deal, r))
    } else {
        previous_principal_date(deal)
    };
    let floor = rule_start.unwrap_or(deal.deal_date).max(deal.deal_date);
    prev.map(|d| d.max(floor)).unwrap_or(floor)
}

fn interest_payment_dates(
    deal: &Deal,
    spec: &RateSpec,
    principal_dates: &[Date],
    explicit: &[Date],
) -> Result<Vec<Date>> {
    let (report, maturity) = (deal.report_date, deal.maturity_date);
    let mut dates: Vec<Date> = if !explicit.is_empty() {
        explicit
            .iter()
            .copied()
            .filter(|d| report < *d && *d <= maturity)
            .collect()
    } else if has_period(&spec.payment_rule) {
        spec.payment_rule.as_ref().unwrap().payment_dates(
            report,
            maturity,
            true,
            deal.merge_final_stub,
        )?
    } else {
        principal_dates.to_vec()
    };
    if maturity > report {
        dates.push(maturity);
    }
    dates.sort();
    dates.dedup();
    Ok(dates)
}

struct Leg<'a> {
    spec: &'a RateSpec,
    event_type: EventType,
    pay_dates: Vec<Date>,
    accrued_from: Date,
    accrued: f64,
    period_start: Date,
}

pub fn build_cashflows(
    deal: &Deal,
    indicators: &dyn IndicatorSource,
    cfg: &CalcConfig,
) -> Result<Vec<CashFlow>> {
    build_cashflows_with_models(deal, indicators, cfg, &DEFAULT_MODELS)
}

pub fn build_cashflows_with_models(
    deal: &Deal,
    indicators: &dyn IndicatorSource,
    cfg: &CalcConfig,
    models: &ModelRegistry,
) -> Result<Vec<CashFlow>> {
    let mut normalized = normalize_deal(deal)?;
    if normalized.prepayment.is_none() {
        normalized.prepayment = cfg.prepayment_for(&normalized);
    }
    let deal = &normalized;
    if let Some(prepayment) = &deal.prepayment {
        models.validate(prepayment)?;
    }
    let rates = RateEngine::new(deal, indicators, cfg.day_count(deal));
    let mut plan = PrincipalPlan::new(deal, &rates)?;
    let (main_from, main_accrued) = match deal.accrued_interest {
        Some(a) => (deal.report_date, a),
        None => (main_accrual_start(deal), 0.0),
    };
    let mut legs = vec![Leg {
        spec: &deal.rate_spec,
        event_type: EventType::Interest,
        pay_dates: interest_payment_dates(
            deal,
            &deal.rate_spec,
            &plan.dates,
            &deal.interest_payment_dates,
        )?,
        accrued_from: main_from,
        accrued: main_accrued,
        period_start: main_from,
    }];
    if let Some(sub) = &deal.sub_rate_spec {
        let from = sub_accrual_start(deal, sub);
        legs.push(Leg {
            spec: sub,
            event_type: EventType::SubPayment,
            pay_dates: interest_payment_dates(deal, sub, &plan.dates, &[])?,
            accrued_from: from,
            accrued: 0.0,
            period_start: from,
        });
    }
    let main_repricing = rates.repricing_events(&deal.rate_spec)?;
    let sub_repricing = deal
        .sub_rate_spec
        .as_ref()
        .map(|s| rates.repricing_events(s))
        .transpose()?
        .unwrap_or_default();
    let mut events = plan.dates.clone();
    for leg in &legs {
        events.extend(&leg.pay_dates);
    }
    events.extend(&main_repricing);
    events.extend(&sub_repricing);
    events.push(deal.maturity_date);
    events.sort();
    events.dedup();

    let mut balance = deal.outstanding_principal;
    let mut previous_principal = previous_principal_date(deal)
        .unwrap_or(deal.report_date)
        .max(deal.deal_date);
    let mut out = Vec::with_capacity(events.len() * 3);
    for event in events {
        for leg in &mut legs {
            if event > leg.accrued_from {
                leg.accrued += balance * rates.period_rate(leg.spec, leg.accrued_from, event)?;
                leg.accrued_from = event;
            }
            if !leg.accrued.is_finite() {
                crate::domain::error::bail!("non-finite accrued interest");
            }
        }
        let capitalized =
            if deal.capitalize_interest && legs[0].pay_dates.binary_search(&event).is_ok() {
                (legs[0].accrued * 100.0).round() / 100.0
            } else {
                0.0
            };
        let funded_balance = balance + capitalized;
        let scheduled = plan.scheduled(deal, &rates, event, funded_balance)?;
        let after_scheduled = funded_balance - scheduled;
        let principal_date = plan.dates.binary_search(&event).is_ok();
        let prepayment = if principal_date {
            let amount = models.amount(
                deal,
                &PrepaymentContext {
                    date: event,
                    period_start: previous_principal,
                    annual_rate: rates.annual_rate_on(&deal.rate_spec, event)?,
                    balance_after_scheduled: after_scheduled,
                },
            )?;
            previous_principal = event;
            amount
        } else {
            0.0
        };
        let after = after_scheduled - prepayment;
        if !funded_balance.is_finite()
            || funded_balance * balance < -1e-8
            || !after.is_finite()
            || after * funded_balance < -1e-8
            || after.abs() > funded_balance.abs() + 1e-6
        {
            crate::domain::error::bail!("invalid balance after principal payment");
        }
        let after = if after.abs() < 1e-8 { 0.0 } else { after };
        let payoff = balance.abs() > 1e-8 && after == 0.0;
        for leg in &mut legs {
            if leg.pay_dates.binary_search(&event).is_ok() || payoff {
                let interest = if deal.capitalize_interest && leg.event_type == EventType::Interest
                {
                    (leg.accrued * 100.0).round() / 100.0
                } else {
                    leg.accrued
                };
                if interest.abs() > CF_EPS {
                    out.push(CashFlow {
                        deal_id: deal.deal_id,
                        cashflow_date: event,
                        event_type: leg.event_type,
                        currency: deal.currency.clone(),
                        interest_period_start: leg.period_start,
                        interest_period_end: event,
                        principal_cf: 0.0,
                        interest_cf: interest,
                        balance_before: balance,
                        balance_after: balance,
                    });
                }
                leg.accrued = 0.0;
                leg.period_start = event;
            }
        }
        if capitalized.abs() > CF_EPS {
            out.push(principal_flow(
                deal,
                event,
                EventType::Principal,
                -capitalized,
                balance,
                funded_balance,
            ));
        }
        if scheduled.abs() > CF_EPS {
            out.push(principal_flow(
                deal,
                event,
                EventType::Principal,
                scheduled,
                funded_balance,
                after_scheduled,
            ));
        }
        if prepayment.abs() > CF_EPS {
            out.push(principal_flow(
                deal,
                event,
                EventType::Prepayment,
                prepayment,
                after_scheduled,
                after,
            ));
            plan.after_prepayment(deal, event, after);
        }
        for (dates, kind) in [
            (&main_repricing, EventType::Repricing),
            (&sub_repricing, EventType::SubRepricing),
        ] {
            if dates.binary_search(&event).is_ok()
                && event < deal.maturity_date
                && after.abs() > 1e-8
            {
                out.push(principal_flow(deal, event, kind, 0.0, after, after));
            }
        }
        balance = after;
        if payoff {
            break;
        }
    }
    let total_principal: f64 = out.iter().map(|cf| cf.principal_cf).sum();
    if balance.abs() > 1e-6
        || (total_principal - deal.outstanding_principal).abs()
            > 1e-6 * deal.outstanding_principal.abs().max(1.0)
    {
        crate::domain::error::bail!("principal conservation failed");
    }
    Ok(out)
}

fn principal_flow(
    deal: &Deal,
    date: Date,
    kind: EventType,
    amount: f64,
    before: f64,
    after: f64,
) -> CashFlow {
    CashFlow {
        deal_id: deal.deal_id,
        cashflow_date: date,
        event_type: kind,
        currency: deal.currency.clone(),
        interest_period_start: date,
        interest_period_end: date,
        principal_cf: amount,
        interest_cf: 0.0,
        balance_before: before,
        balance_after: after,
    }
}
