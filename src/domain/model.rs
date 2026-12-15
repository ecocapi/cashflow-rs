use crate::domain::dates::{Date, DateExt, DayCount, ScheduleRule};
use crate::domain::error::{bail, Result};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateType {
    Fixed,
    Float,
}

impl RateType {
    pub fn parse(s: &str) -> Result<RateType> {
        match s.trim().to_ascii_uppercase().as_str() {
            "FIXED" => Ok(RateType::Fixed),
            "FLOAT" => Ok(RateType::Float),
            other => bail!("unsupported rate type: {other:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discriminator {
    Simple,
    Rgm,
    Ann,
}

impl Discriminator {
    pub fn parse(s: &str) -> Result<Discriminator> {
        match s.trim().to_ascii_uppercase().as_str() {
            "SIMPLE" => Ok(Discriminator::Simple),
            "RGM" => Ok(Discriminator::Rgm),
            "ANN" => Ok(Discriminator::Ann),
            other => bail!("unsupported discriminator: {other:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventType {
    Interest,
    SubPayment,
    Principal,
    Prepayment,
    Repricing,
    SubRepricing,
}

impl EventType {
    pub fn as_str(self) -> &'static str {
        match self {
            EventType::Interest => "INTEREST",
            EventType::SubPayment => "sub_payment",
            EventType::Principal => "PRINCIPAL",
            EventType::Prepayment => "PREPAYMENT",
            EventType::Repricing => "REPRICING",
            EventType::SubRepricing => "sub_repricing",
        }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lag {
    Months(i32),
    Days(i32),
}

impl Lag {
    pub fn parse(s: &str) -> Result<Lag> {
        let s = s.trim();
        let unit = s
            .chars()
            .last()
            .ok_or_else(|| crate::domain::error::Error::new("empty lag"))?;
        if !matches!(unit, 'M' | 'm' | 'D' | 'd') {
            bail!("unsupported indicator lag: {s:?}");
        }
        let num = &s[..s.len() - 1];
        let n: i32 = num.trim_start_matches('+').parse().map_err(|_| {
            crate::domain::error::Error::new(format!("unsupported indicator lag: {s:?}"))
        })?;
        match unit {
            'M' | 'm' if n.unsigned_abs() <= 12_000 => Ok(Lag::Months(n)),
            'D' | 'd' if n.unsigned_abs() <= 366_000 => Ok(Lag::Days(n)),
            _ => bail!("unsupported indicator lag: {s:?}"),
        }
    }

    pub fn apply(self, d: Date) -> Date {
        match self {
            Lag::Months(n) => d.add_months(n),
            Lag::Days(n) => d.add_days(n),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DatedRate {
    pub date: Date,
    pub rate: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrincipalPayment {
    pub date: Date,
    pub amount: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RateSpec {
    pub rate_type: RateType,
    pub interest_rate: f64,
    pub indicator: Option<String>,
    pub indicator_rate: Option<f64>,
    pub payment_rule: Option<ScheduleRule>,
    pub repricing_rule: Option<ScheduleRule>,
    pub repricing_dates: Vec<Date>,
    pub rate_schedule: Vec<DatedRate>,
    pub fixed_rate_schedule: Vec<DatedRate>,
    pub cap: Option<f64>,
    pub floor: Option<f64>,
    pub coefficient: Option<f64>,
    pub indicator_lag: Option<Lag>,
    pub first_repricing_event: Option<bool>,
    pub opening_rate: Option<(Date, f64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Deal {
    pub deal_id: i64,
    pub deal_date: Date,
    pub report_date: Date,
    pub maturity_date: Date,
    pub currency: String,
    pub discriminator: Discriminator,
    pub start_principal: Option<f64>,
    pub outstanding_principal: f64,
    pub accrued_interest: Option<f64>,
    pub day_count: DayCount,
    pub rate_spec: RateSpec,
    pub sub_rate_spec: Option<RateSpec>,
    pub principal_rule: Option<ScheduleRule>,
    pub interest_payment_dates: Vec<Date>,
    pub principal_payments: Vec<PrincipalPayment>,
    pub product: Option<String>,
    pub behavior_model: Option<String>,
    pub prepayment: Option<crate::domain::prepayment::PrepaymentConfig>,
    pub merge_final_stub: bool,
    pub capitalize_interest: bool,
    pub warnings: Vec<CalculationWarning>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct CalculationWarning {
    pub code: String,
    pub field: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CashFlow {
    pub deal_id: i64,
    pub cashflow_date: Date,
    pub event_type: EventType,
    pub currency: String,
    pub interest_period_start: Date,
    pub interest_period_end: Date,
    /// Principal of this event: scheduled (`Principal`) or behavioural (`Prepayment`).
    pub principal_cf: f64,
    /// Interest of this event: client rate (`Interest`) or subsidy leg (`SubPayment`).
    pub interest_cf: f64,
    pub balance_before: f64,
    pub balance_after: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscountedCashFlow {
    pub cashflow: CashFlow,
    pub curve_date: Date,
    pub discount_time: f64,
    pub zero_rate: f64,
    pub discount_factor: f64,
    pub discounted_principal_cf: f64,
    pub discounted_interest_cf: f64,
    pub discounted_subsidy_cf: f64,
    pub discounted_prepayment_cf: f64,
    pub discounted_total_cf: f64,
}

impl CashFlow {
    pub fn total(&self) -> f64 {
        self.principal_cf + self.interest_cf
    }

    /// Interest of the second rate leg (`sub_*` columns): the subsidy paid on top of the
    /// client rate, e.g. state compensation on subsidised loans.
    pub fn subsidy_cf(&self) -> f64 {
        if self.event_type == EventType::SubPayment {
            self.interest_cf
        } else {
            0.0
        }
    }

    /// Behavioural prepayment of principal (see `domain::prepayment`).
    pub fn prepayment_cf(&self) -> f64 {
        if self.event_type == EventType::Prepayment {
            self.principal_cf
        } else {
            0.0
        }
    }
}
