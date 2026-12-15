//! Behavioural prepayment.
//!
//! Monthly behavioural rates are applied to the balance after scheduled principal. A deal
//! gets its settings from its own `prepayment_*` columns, or, when it has none, from a
//! [`PrepaymentPolicy`]: an annual CPR per `behavior_model_cd` chosen per request or
//! portfolio. A deal whose model the policy does not know keeps its contractual schedule.
use crate::domain::dates::{correct_date, Date, DateExt, Period};
use crate::domain::error::{bail, Error, Result};
use crate::domain::model::Deal;
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

pub const MAX_MONTHLY_RATE: f64 = 0.02;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepaymentMode {
    ReducePayment,
    ReduceTerm,
}

impl PrepaymentMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "reduce_payment" => Ok(Self::ReducePayment),
            "reduce_term" => Ok(Self::ReduceTerm),
            _ => bail!("unsupported prepayment_mode: {s:?}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    pub code: String,
    pub monthly_rate: f64,
    #[serde(default)]
    pub parameters: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrepaymentConfig {
    pub mode: PrepaymentMode,
    pub models: Vec<ModelSpec>,
}

#[derive(Clone, Copy, Debug)]
pub struct PrepaymentContext {
    pub date: Date,
    pub period_start: Date,
    pub annual_rate: f64,
    pub balance_after_scheduled: f64,
}

/// New models can inspect every deal field and accept their own numeric parameters.
pub trait PrepaymentModel: Send + Sync {
    fn monthly_rate(&self, deal: &Deal, spec: &ModelSpec, ctx: &PrepaymentContext) -> Result<f64>;
}

#[derive(Default)]
pub struct ModelRegistry {
    models: HashMap<String, Arc<dyn PrepaymentModel>>,
}

impl ModelRegistry {
    pub fn register(&mut self, code: impl Into<String>, model: impl PrepaymentModel + 'static) {
        self.models
            .insert(code.into().to_ascii_uppercase(), Arc::new(model));
    }

    pub fn validate(&self, cfg: &PrepaymentConfig) -> Result<()> {
        if cfg.models.is_empty() {
            bail!("prepayment_models must not be empty");
        }
        let mut total = 0.0;
        for spec in &cfg.models {
            if !self.models.contains_key(&spec.code.to_ascii_uppercase()) {
                bail!("unknown prepayment model: {:?}", spec.code);
            }
            check_rate(spec.monthly_rate)?;
            if spec.parameters.values().any(|v| !v.is_finite()) {
                bail!("prepayment model parameters must be finite");
            }
            total += spec.monthly_rate;
        }
        check_rate(total)
    }

    pub fn amount(&self, deal: &Deal, ctx: &PrepaymentContext) -> Result<f64> {
        let Some(cfg) = &deal.prepayment else {
            return Ok(0.0);
        };
        let mut monthly = 0.0;
        for spec in &cfg.models {
            let model = self
                .models
                .get(&spec.code.to_ascii_uppercase())
                .ok_or_else(|| Error::new(format!("unknown prepayment model: {:?}", spec.code)))?;
            let value = model.monthly_rate(deal, spec, ctx)?;
            check_rate(value)?;
            monthly += value;
        }
        check_rate(monthly)?;
        let fraction = 1.0 - (1.0 - monthly).powf(payment_months(deal, ctx)?);
        Ok(ctx.balance_after_scheduled * fraction.clamp(0.0, 1.0))
    }
}

fn check_rate(rate: f64) -> Result<()> {
    if !rate.is_finite() || !(0.0..=MAX_MONTHLY_RATE + 1e-12).contains(&rate) {
        bail!("combined monthly prepayment rate must be between 0 and 0.02, got {rate}");
    }
    Ok(())
}

fn payment_months(deal: &Deal, ctx: &PrepaymentContext) -> Result<f64> {
    if let Some(rule) = &deal.principal_rule {
        if matches!(rule.period, Some(Period::Months(_))) {
            let day = rule
                .day_num
                .or_else(|| rule.start_date.map(|d| d.day() as i32));
            if let Some(day) = day {
                // Clipping February must preserve one contractual month when the
                // following payment returns to day 30/31.
                if correct_date(day, ctx.period_start)? == ctx.period_start
                    && correct_date(day, ctx.date)? == ctx.date
                {
                    return Ok(((ctx.date.year() - ctx.period_start.year()) * 12
                        + ctx.date.month() as i32
                        - ctx.period_start.month() as i32)
                        .max(0) as f64);
                }
            }
        }
    }
    Ok(calendar_months(ctx.period_start, ctx.date))
}

pub fn calendar_months(start: Date, end: Date) -> f64 {
    if end <= start {
        return 0.0;
    }
    let mut months = (end.year() - start.year()) * 12 + end.month() as i32 - start.month() as i32;
    if start.add_months(months) > end {
        months -= 1;
    }
    let anchor = start.add_months(months);
    let next = start.add_months(months + 1);
    months as f64 + anchor.days_until(end) as f64 / anchor.days_until(next) as f64
}

struct Constant;
impl PrepaymentModel for Constant {
    fn monthly_rate(
        &self,
        _deal: &Deal,
        spec: &ModelSpec,
        _ctx: &PrepaymentContext,
    ) -> Result<f64> {
        if !spec.parameters.is_empty() {
            bail!("constant prepayment model accepts no parameters");
        }
        Ok(spec.monthly_rate)
    }
}

struct RateSensitive;
impl PrepaymentModel for RateSensitive {
    fn monthly_rate(&self, _deal: &Deal, spec: &ModelSpec, ctx: &PrepaymentContext) -> Result<f64> {
        let parameter = |key: &str| {
            spec.parameters
                .get(key)
                .copied()
                .ok_or_else(|| Error::new(format!("rate_sensitive requires {key}")))
        };
        if spec
            .parameters
            .keys()
            .any(|k| k != "reference_rate" && k != "sensitivity")
        {
            bail!("unsupported rate_sensitive parameter");
        }
        Ok((spec.monthly_rate
            + parameter("sensitivity")? * (ctx.annual_rate - parameter("reference_rate")?))
        .max(0.0))
    }
}

pub static DEFAULT_MODELS: LazyLock<ModelRegistry> = LazyLock::new(|| {
    let mut registry = ModelRegistry::default();
    registry.register("CONSTANT", Constant);
    registry.register("RATE_SENSITIVE", RateSensitive);
    // Legacy dataset labels are aliases, not calibrated product-specific models.
    for code in [
        "PREPAYMENT_CONSUMER",
        "PREPAYMENT_MORTGAGE",
        "PREPAYMENT_AUTO",
        "PREPAYMENT_MR8_CRED",
        "PREPAYMENT_MR8_DEP",
    ] {
        registry.register(code, Constant);
    }
    registry
});

/// Highest annual CPR a policy may set: the monthly cap compounded over a year.
pub fn max_annual_cpr() -> f64 {
    1.0 - (1.0 - MAX_MONTHLY_RATE).powi(12)
}

/// Annual CPR by behaviour model code (upper case), for deals without prepayment settings
/// of their own.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PrepaymentPolicy {
    rates: BTreeMap<String, f64>,
}

impl PrepaymentPolicy {
    /// Rates used when nothing else is configured. Conservative, scenario independent
    /// assumptions; replace them with the bank's calibrated values via `with_rates`.
    pub fn standard() -> Self {
        Self::default().with_rates([
            ("PREPAYMENT_MORTGAGE", 0.12),
            ("PREPAYMENT_CONSUMER", 0.20),
            ("PREPAYMENT_AUTO", 0.15),
            ("PREPAYMENT_MR8_CRED", 0.10),
            ("PREPAYMENT_MR8_DEP", 0.08),
        ])
    }

    /// Sets or replaces rates; codes are case insensitive.
    pub fn with_rates<K: AsRef<str>>(mut self, rates: impl IntoIterator<Item = (K, f64)>) -> Self {
        for (code, cpr) in rates {
            self.rates
                .insert(code.as_ref().trim().to_ascii_uppercase(), cpr);
        }
        self
    }

    /// Parses `CODE=CPR[,CODE=CPR]` on top of the standard rates (`CPR` is a fraction).
    pub fn parse(spec: &str) -> Result<Self> {
        let mut rates = Vec::new();
        for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some((code, value)) = item.split_once('=') else {
                bail!("prepayment rate must look like CODE=0.12, got {item:?}");
            };
            let cpr: f64 = value.trim().parse().map_err(|_| {
                Error::new(format!(
                    "prepayment rate of {code} is not a number: {value:?}"
                ))
            })?;
            rates.push((code.to_string(), cpr));
        }
        let policy = Self::standard().with_rates(rates);
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        let max = max_annual_cpr();
        for (code, cpr) in &self.rates {
            if !cpr.is_finite() || !(0.0..=max + 1e-12).contains(cpr) {
                bail!(
                    "prepayment rate of {code} must be in [0, {max:.4}] (monthly rate at most {MAX_MONTHLY_RATE}), got {cpr}"
                );
            }
        }
        Ok(())
    }

    pub fn rates(&self) -> &BTreeMap<String, f64> {
        &self.rates
    }

    /// Annual CPR for a deal by its behaviour model, or `None` when it keeps its schedule.
    pub fn cpr(&self, deal: &Deal) -> Option<f64> {
        let code = deal.behavior_model.as_deref()?.trim().to_ascii_uppercase();
        let cpr = explicit_cpr(&code).or_else(|| self.rates.get(&code).copied())?;
        (cpr > 0.0).then_some(cpr)
    }

    /// Settings equivalent to a constant annual CPR: the same monthly rate every month,
    /// the term kept and the payment lowered.
    pub fn config_for_cpr(cpr: f64) -> PrepaymentConfig {
        let monthly = (1.0 - (1.0 - cpr).powf(1.0 / 12.0)).clamp(0.0, MAX_MONTHLY_RATE);
        PrepaymentConfig {
            mode: PrepaymentMode::ReducePayment,
            models: vec![ModelSpec {
                code: "CONSTANT".into(),
                monthly_rate: monthly,
                parameters: BTreeMap::new(),
            }],
        }
    }
}

/// `CPR:0.12`, `CPR=0.12`, `CPR_12` or `CPR12` (a whole number is read as percent).
fn explicit_cpr(code: &str) -> Option<f64> {
    let rest = code
        .strip_prefix("CPR")?
        .trim_start_matches([':', '=', '_', ' ']);
    let v: f64 = rest.replace(',', ".").parse().ok()?;
    let v = if v >= 1.0 { v / 100.0 } else { v };
    (0.0..=max_annual_cpr()).contains(&v).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_codes() {
        assert_eq!(explicit_cpr("CPR:0.12"), Some(0.12));
        assert_eq!(explicit_cpr("CPR_15"), Some(0.15));
        assert_eq!(explicit_cpr("CPR7.5"), Some(0.075));
        assert_eq!(explicit_cpr("PREPAYMENT_AUTO"), None);
    }

    #[test]
    fn policy_lookup() {
        let p = PrepaymentPolicy::parse("PREPAYMENT_AUTO=0.2").unwrap();
        assert_eq!(p.rates()["PREPAYMENT_AUTO"], 0.2);
        assert_eq!(p.rates()["PREPAYMENT_MORTGAGE"], 0.12);
        assert!(PrepaymentPolicy::parse("X=0.5").is_err());
        assert!(PrepaymentPolicy::parse("X").is_err());
    }

    #[test]
    fn cpr_becomes_a_valid_constant_monthly_model() {
        let cfg = PrepaymentPolicy::config_for_cpr(0.12);
        DEFAULT_MODELS.validate(&cfg).unwrap();
        let m = cfg.models[0].monthly_rate;
        assert!((1.0 - (1.0 - m).powi(12) - 0.12).abs() < 1e-12);
        DEFAULT_MODELS
            .validate(&PrepaymentPolicy::config_for_cpr(max_annual_cpr()))
            .unwrap();
    }
}
