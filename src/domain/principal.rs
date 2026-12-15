use crate::domain::cashflow::main_accrual_start;
use crate::domain::dates::{Date, Period};
use crate::domain::error::{bail, Result};
use crate::domain::model::{Deal, Discriminator, PrincipalPayment};
use crate::domain::rates::RateEngine;

const EPS: f64 = 1e-9;

fn direction(v: f64) -> f64 {
    if v < 0.0 {
        -1.0
    } else {
        1.0
    }
}

pub fn principal_payment_dates(deal: &Deal) -> Result<Vec<Date>> {
    match &deal.principal_rule {
        Some(rule) if rule.period.is_some() => rule.payment_dates(
            deal.report_date,
            deal.maturity_date,
            true,
            deal.merge_final_stub,
        ),
        _ => Ok(if deal.maturity_date > deal.report_date {
            vec![deal.maturity_date]
        } else {
            vec![]
        }),
    }
}

pub fn build_principal_schedule(deal: &Deal, rates: &RateEngine) -> Result<Vec<PrincipalPayment>> {
    if deal.outstanding_principal == 0.0 {
        return Ok(vec![]);
    }
    if !deal.principal_payments.is_empty() {
        return reconcile_explicit_payments(deal);
    }
    match deal.discriminator {
        Discriminator::Simple => Ok(vec![PrincipalPayment {
            date: deal.maturity_date,
            amount: deal.outstanding_principal,
        }]),
        Discriminator::Rgm => {
            build_regular(deal.outstanding_principal, &principal_payment_dates(deal)?)
        }
        Discriminator::Ann => build_annuity(deal, rates),
    }
}

pub fn build_regular(principal: f64, dates: &[Date]) -> Result<Vec<PrincipalPayment>> {
    if dates.is_empty() {
        bail!("at least one payment date is required");
    }
    let dir = direction(principal);
    let mut remaining = principal.abs();
    let regular = remaining / dates.len() as f64;
    let mut out = Vec::with_capacity(dates.len());
    for (i, d) in dates.iter().enumerate() {
        let amount = if i + 1 == dates.len() {
            remaining
        } else {
            regular.min(remaining)
        };
        if amount > EPS {
            out.push(PrincipalPayment {
                date: *d,
                amount: amount * dir,
            });
        }
        remaining -= amount;
    }
    Ok(out)
}

pub fn annuity_payment(principal: f64, period_rate: f64, n: usize) -> f64 {
    if n == 0 {
        return principal;
    }
    if period_rate.abs() < 1e-15 {
        return principal / n as f64;
    }
    principal * period_rate / (1.0 - (1.0 + period_rate).powi(-(n as i32)))
}

/// Contractual principal only; behavioural repayments are separate cash-flow events.
pub fn build_annuity(deal: &Deal, rates: &RateEngine) -> Result<Vec<PrincipalPayment>> {
    let normalized = crate::domain::validation::normalize_deal(deal)?;
    let mut plan = PrincipalPlan::new(&normalized, rates)?;
    let mut balance = normalized.outstanding_principal;
    let mut out = Vec::with_capacity(plan.dates.len());
    for date in plan.dates.clone() {
        let amount = plan.scheduled(&normalized, rates, date, balance)?;
        out.push(PrincipalPayment { date, amount });
        balance -= amount;
    }
    Ok(out)
}

/// Mutable contractual plan. Behavioural repayments update the next instalment
/// or preserve it and shorten the term, according to the requested mode.
pub(crate) struct PrincipalPlan {
    pub dates: Vec<Date>,
    explicit: Option<std::collections::BTreeMap<Date, f64>>,
    regular: f64,
    payment: f64,
    used_rate: f64,
    nominal: f64,
    previous: Date,
    carried_interest: f64,
}

impl PrincipalPlan {
    pub fn new(deal: &Deal, rates: &RateEngine) -> Result<Self> {
        let explicit = if deal.principal_payments.is_empty() {
            None
        } else {
            Some(
                reconcile_explicit_payments(deal)?
                    .into_iter()
                    .map(|p| (p.date, p.amount))
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
        };
        let mut dates: Vec<Date> = if let Some(p) = &explicit {
            p.keys().copied().collect()
        } else if deal.discriminator == Discriminator::Simple {
            vec![deal.maturity_date]
        } else {
            principal_payment_dates(deal)?
        };
        if dates.is_empty() && deal.outstanding_principal == 0.0 {
            dates.push(deal.maturity_date);
        }
        let nominal = deal
            .principal_rule
            .as_ref()
            .and_then(|r| r.period)
            .and_then(Period::nominal_year_fraction)
            .unwrap_or(1.0 / 12.0);
        let previous = if deal.accrued_interest.is_some() {
            deal.report_date
        } else {
            deal.principal_rule
                .as_ref()
                .and_then(|r| crate::domain::cashflow::last_payment_on_report(deal, r))
                .map(|d| d.max(deal.deal_date))
                .unwrap_or_else(|| main_accrual_start(deal))
        };
        let rate = rates.annual_rate_on(&deal.rate_spec, previous)?;
        let balance = deal.outstanding_principal.abs();
        let n = dates.len();
        if deal.discriminator == Discriminator::Ann
            && (!rate.is_finite() || 1.0 + rate * nominal <= 0.0)
        {
            bail!("invalid annuity period rate");
        }
        if n == 0 {
            bail!("at least one payment date is required");
        }
        Ok(Self {
            dates,
            explicit,
            regular: balance / n as f64,
            payment: annuity_payment(balance, rate * nominal, n),
            used_rate: rate,
            nominal,
            previous,
            carried_interest: deal.accrued_interest.unwrap_or(0.0)
                * direction(deal.outstanding_principal),
        })
    }

    pub fn scheduled(
        &mut self,
        deal: &Deal,
        rates: &RateEngine,
        date: Date,
        balance: f64,
    ) -> Result<f64> {
        use crate::domain::dates::DateExt;
        let Ok(i) = self.dates.binary_search(&date) else {
            return Ok(0.0);
        };
        if balance.abs() < EPS {
            return Ok(0.0);
        }
        let magnitude = balance.abs();
        let amount = if i + 1 == self.dates.len() {
            magnitude
        } else if let Some(explicit) = &self.explicit {
            explicit[&date].abs().min(magnitude)
        } else {
            match deal.discriminator {
                Discriminator::Simple => magnitude,
                Discriminator::Rgm => self.regular.min(magnitude),
                Discriminator::Ann => {
                    let rate = rates.annual_rate_on(&deal.rate_spec, date.add_days(-1))?;
                    if (rate - self.used_rate).abs() > 1e-12 {
                        self.used_rate = rate;
                        self.payment =
                            annuity_payment(magnitude, rate * self.nominal, self.dates.len() - i);
                    }
                    let interest = magnitude
                        * rates.period_rate(&deal.rate_spec, self.previous, date)?
                        + self.carried_interest;
                    (self.payment - interest).clamp(0.0, magnitude)
                }
            }
        };
        self.previous = date;
        self.carried_interest = 0.0;
        if !amount.is_finite() {
            bail!("non-finite principal payment");
        }
        Ok(amount * direction(balance))
    }

    pub fn after_prepayment(&mut self, deal: &Deal, date: Date, balance: f64) {
        use crate::domain::prepayment::PrepaymentMode;
        let left = self.dates.iter().filter(|d| **d > date).count();
        if left > 0
            && deal
                .prepayment
                .as_ref()
                .is_some_and(|c| c.mode == PrepaymentMode::ReducePayment)
        {
            if let Some(explicit) = &mut self.explicit {
                let future: f64 = explicit
                    .iter()
                    .filter(|(d, _)| **d > date)
                    .map(|(_, a)| a.abs())
                    .sum();
                if future > EPS {
                    for (_, amount) in explicit.iter_mut().filter(|(d, _)| **d > date) {
                        *amount *= balance.abs() / future;
                    }
                }
            }
            self.regular = balance.abs() / left as f64;
            self.payment = annuity_payment(balance.abs(), self.used_rate * self.nominal, left);
        }
    }
}

pub fn reconcile_explicit_payments(deal: &Deal) -> Result<Vec<PrincipalPayment>> {
    let dir = direction(deal.outstanding_principal);
    let mut grouped: Vec<(Date, f64)> = Vec::new();
    for p in &deal.principal_payments {
        if p.date <= deal.report_date {
            continue;
        }
        if p.date > deal.maturity_date {
            bail!(
                "principal payment date {} is after maturity {}",
                p.date,
                deal.maturity_date
            );
        }
        let magnitude = p.amount * dir;
        if magnitude < 0.0 {
            bail!(
                "principal payment has a sign opposite to the balance on {}: {}",
                p.date,
                p.amount
            );
        }
        match grouped.iter_mut().find(|g| g.0 == p.date) {
            Some(g) => g.1 += magnitude,
            None => grouped.push((p.date, magnitude)),
        }
    }
    grouped.sort_by_key(|g| g.0);

    let mut remaining = deal.outstanding_principal.abs();
    let mut out: Vec<PrincipalPayment> = Vec::new();
    for (date, requested) in grouped {
        if remaining <= EPS {
            break;
        }
        let amount = requested.min(remaining);
        if amount > EPS {
            out.push(PrincipalPayment {
                date,
                amount: amount * dir,
            });
            remaining -= amount;
        }
    }
    if remaining > 1e-6 {
        match out.last_mut() {
            Some(last) if last.date == deal.maturity_date => last.amount += remaining * dir,
            _ => out.push(PrincipalPayment {
                date: deal.maturity_date,
                amount: remaining * dir,
            }),
        }
    }
    Ok(out)
}
