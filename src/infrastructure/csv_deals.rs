use crate::domain::dates::{parse_date, Date, DayCount, Period, ScheduleRule};
use crate::domain::error::{bail, Error, Result};
use crate::domain::model::*;
use chrono::Datelike;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct DealRow {
    report_dttm: String,
    discriminator: String,
    deal_id: i64,
    currency_id: String,
    start_principal_amt: Option<f64>,
    current_principal_amt: f64,
    deal_dttm: String,
    maturity_dttm: String,
    rate_type_cd: String,
    interest_rate: f64,
    base_indicator_rate: Option<f64>,
    base_indicator: Option<String>,
    interest_payment_rule_start_dttm: Option<String>,
    interest_payment_rule_period_cd: Option<String>,
    interest_payment_rule_day_num: Option<i32>,
    day_convention_cd: String,
    regular_payment_rule_start_dttm: Option<String>,
    regular_payment_rule_period_cd: Option<String>,
    regular_payment_rule_day_num: Option<i32>,
    repricing_rule_start_dttm: Option<String>,
    repricing_rule_period_cd: Option<String>,
    repricing_rule_day_num: Option<i32>,
    accrued_interest: Option<f64>,
    product: Option<String>,
    behavior_model_cd: Option<String>,
    #[serde(default)]
    prepayment_rate_monthly: Option<f64>,
    #[serde(default)]
    prepayment_mode: Option<String>,
    #[serde(default)]
    prepayment_models: Option<String>,
    interest_payment: Option<String>,
    principal_payment: Option<String>,
    repricing_dttm_schedule: Option<String>,
    repricing_dttm_rate_schedule: Option<String>,
    repricing_dttm_rate_schedule_fixed: Option<String>,
    cap_limit_interest_rate: Option<f64>,
    floor_limit_interest_rate: Option<f64>,
    sub_rate_type_cd: Option<String>,
    sub_interest_rate: Option<f64>,
    sub_float_indicator: Option<String>,
    sub_payment_rule_period_cd: Option<String>,
    sub_payment_rule_day_num: Option<i32>,
    sub_payment_rule_start_dttm: Option<String>,
    sub_repricing_rule_start_dttm: Option<String>,
    sub_repricing_rule_period_cd: Option<String>,
    sub_repricing_rule_day_num: Option<i32>,
    sub_cap_limit_interest_rate: Option<f64>,
    sub_floor_limit_interest_rate: Option<f64>,
    sub_coeff_index: Option<f64>,
    deal_report_dttm: Option<String>,
    sub_repricing_rule_first_event_flg: Option<u8>,
    repricing_rule_first_event_flg: Option<u8>,
    current_period_interest_rate: Option<f64>,
    current_period_base_indicator_rate: Option<f64>,
    one_last_payment_flg: Option<u8>,
    capitalization_flg: Option<u8>,
    coeff_index: Option<f64>,
    indicator_lag_cd: Option<String>,
    sub_indicator_lag_cd: Option<String>,
}

fn non_empty(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn opt<T>(v: &Option<String>, col: &str, f: impl Fn(&str) -> Result<T>) -> Result<Option<T>> {
    non_empty(v)
        .map(|s| f(s).map_err(|e| e.context(format!("column {col:?}"))))
        .transpose()
}

fn req_date(v: &str, col: &str) -> Result<Date> {
    parse_date(v).map_err(|e| e.context(format!("column {col:?}")))
}

fn date_list(s: &str) -> Result<Vec<Date>> {
    s.split_whitespace().map(parse_date).collect()
}

fn dated_pairs(s: &str) -> Result<Vec<(Date, f64)>> {
    s.split_whitespace()
        .map(|item| {
            let (d, v) = item
                .split_once(',')
                .ok_or_else(|| Error::new(format!("invalid dated value: {item:?}")))?;
            let v: f64 = v
                .parse()
                .map_err(|_| Error::new(format!("not a number: {v:?}")))?;
            Ok((parse_date(d)?, v))
        })
        .collect()
}

fn dated_rates(v: &Option<String>, col: &str) -> Result<Vec<DatedRate>> {
    Ok(opt(v, col, dated_pairs)?
        .unwrap_or_default()
        .into_iter()
        .map(|(date, rate)| DatedRate { date, rate })
        .collect())
}

fn schedule_rule(
    start: &Option<String>,
    period: &Option<String>,
    day: Option<i32>,
    prefix: &str,
) -> Result<Option<ScheduleRule>> {
    let start_date = opt(start, &format!("{prefix}_start_dttm"), parse_date)?;
    let period = opt(period, &format!("{prefix}_period_cd"), Period::parse)?;
    if start_date.is_none() && period.is_none() && day.is_none() {
        return Ok(None);
    }
    Ok(Some(ScheduleRule {
        start_date,
        period,
        day_num: day,
    }))
}

fn main_rate_spec(r: &DealRow) -> Result<RateSpec> {
    Ok(RateSpec {
        rate_type: RateType::parse(&r.rate_type_cd)?,
        interest_rate: r.interest_rate,
        indicator: non_empty(&r.base_indicator).map(String::from),
        indicator_rate: r.base_indicator_rate,
        payment_rule: schedule_rule(
            &r.interest_payment_rule_start_dttm,
            &r.interest_payment_rule_period_cd,
            r.interest_payment_rule_day_num,
            "interest_payment_rule",
        )?,
        repricing_rule: schedule_rule(
            &r.repricing_rule_start_dttm,
            &r.repricing_rule_period_cd,
            r.repricing_rule_day_num,
            "repricing_rule",
        )?,
        repricing_dates: opt(
            &r.repricing_dttm_schedule,
            "repricing_dttm_schedule",
            date_list,
        )?
        .unwrap_or_default(),
        rate_schedule: dated_rates(
            &r.repricing_dttm_rate_schedule,
            "repricing_dttm_rate_schedule",
        )?,
        fixed_rate_schedule: dated_rates(
            &r.repricing_dttm_rate_schedule_fixed,
            "repricing_dttm_rate_schedule_fixed",
        )?,
        cap: r.cap_limit_interest_rate,
        floor: r.floor_limit_interest_rate,
        coefficient: r.coeff_index,
        indicator_lag: opt(&r.indicator_lag_cd, "indicator_lag_cd", Lag::parse)?,
        first_repricing_event: r.repricing_rule_first_event_flg.map(|f| f != 0),
        opening_rate: match (
            r.current_period_interest_rate,
            r.current_period_base_indicator_rate,
        ) {
            (None, None) => None,
            (rate, base) => Some((
                req_date(&r.report_dttm, "report_dttm")?,
                rate.unwrap_or(r.interest_rate) + base.unwrap_or(0.0),
            )),
        },
    })
}

fn sub_rate_spec(r: &DealRow) -> Result<Option<RateSpec>> {
    let Some(rate_type) = non_empty(&r.sub_rate_type_cd) else {
        return Ok(None);
    };
    let Some(interest_rate) = r.sub_interest_rate else {
        bail!("column \"sub_interest_rate\" is required")
    };
    Ok(Some(RateSpec {
        rate_type: RateType::parse(rate_type)?,
        interest_rate,
        indicator: non_empty(&r.sub_float_indicator).map(String::from),
        indicator_rate: None,
        payment_rule: schedule_rule(
            &r.sub_payment_rule_start_dttm,
            &r.sub_payment_rule_period_cd,
            r.sub_payment_rule_day_num,
            "sub_payment_rule",
        )?,
        repricing_rule: schedule_rule(
            &r.sub_repricing_rule_start_dttm,
            &r.sub_repricing_rule_period_cd,
            r.sub_repricing_rule_day_num,
            "sub_repricing_rule",
        )?,
        repricing_dates: vec![],
        rate_schedule: vec![],
        fixed_rate_schedule: vec![],
        cap: r.sub_cap_limit_interest_rate,
        floor: r.sub_floor_limit_interest_rate,
        coefficient: r.sub_coeff_index,
        indicator_lag: opt(&r.sub_indicator_lag_cd, "sub_indicator_lag_cd", Lag::parse)?,
        first_repricing_event: r.sub_repricing_rule_first_event_flg.map(|f| f != 0),
        opening_rate: None,
    }))
}

fn prepayment_config(r: &DealRow) -> Result<Option<crate::domain::prepayment::PrepaymentConfig>> {
    use crate::domain::prepayment::{ModelSpec, PrepaymentConfig, PrepaymentMode};
    let full_models = non_empty(&r.prepayment_models);
    if full_models.is_none()
        && r.prepayment_rate_monthly.is_none()
        && non_empty(&r.prepayment_mode).is_none()
    {
        return Ok(None);
    }
    let mode = PrepaymentMode::parse(
        non_empty(&r.prepayment_mode).ok_or_else(|| Error::new("prepayment_mode is required"))?,
    )?;
    if full_models.is_some()
        && (r.prepayment_rate_monthly.is_some() || non_empty(&r.behavior_model_cd).is_some())
    {
        bail!("use either prepayment_models or behavior_model_cd + prepayment_rate_monthly");
    }
    let models = if let Some(json) = full_models {
        serde_json::from_str::<Vec<ModelSpec>>(json)
            .map_err(|e| Error::new(format!("prepayment_models: {e}")))?
    } else {
        vec![ModelSpec {
            code: non_empty(&r.behavior_model_cd)
                .ok_or_else(|| Error::new("behavior_model_cd is required"))?
                .into(),
            monthly_rate: r
                .prepayment_rate_monthly
                .ok_or_else(|| Error::new("prepayment_rate_monthly is required"))?,
            parameters: Default::default(),
        }]
    };
    let config = PrepaymentConfig { mode, models };
    crate::domain::prepayment::DEFAULT_MODELS.validate(&config)?;
    Ok(Some(config))
}

fn to_deal(r: &DealRow) -> Result<Deal> {
    let report_date = req_date(&r.report_dttm, "report_dttm")?;
    if let Some(drd) = opt(&r.deal_report_dttm, "deal_report_dttm", parse_date)? {
        if drd != report_date {
            bail!("report_dttm and deal_report_dttm differ: {report_date} != {drd}");
        }
    }
    let discriminator = Discriminator::parse(&r.discriminator)?;
    let has_prepayment = non_empty(&r.behavior_model_cd).is_some()
        || non_empty(&r.prepayment_models).is_some()
        || r.prepayment_rate_monthly.is_some()
        || non_empty(&r.prepayment_mode).is_some();
    let (behavior_model, prepayment, warnings) = if discriminator == Discriminator::Simple {
        let warnings = has_prepayment
            .then(crate::domain::validation::simple_prepayment_warning)
            .into_iter()
            .collect();
        (None, None, warnings)
    } else {
        (
            non_empty(&r.behavior_model_cd).map(String::from),
            prepayment_config(r)?,
            Vec::new(),
        )
    };
    let deal_date = req_date(&r.deal_dttm, "deal_dttm")?;
    let mut rate_spec = main_rate_spec(r)?;
    if rate_spec.rate_type == RateType::Float
        && rate_spec.indicator.is_some()
        && non_empty(&r.sub_rate_type_cd).is_none()
        && rate_spec.repricing_rule.is_none()
        && rate_spec.repricing_dates.is_empty()
        && rate_spec.rate_schedule.is_empty()
        && rate_spec.fixed_rate_schedule.is_empty()
    {
        rate_spec.repricing_rule = Some(ScheduleRule {
            start_date: Some(deal_date),
            period: Some(Period::Months(1)),
            day_num: Some(deal_date.day() as i32),
        });
    }
    let deal = Deal {
        deal_id: r.deal_id,
        deal_date,
        report_date,
        maturity_date: req_date(&r.maturity_dttm, "maturity_dttm")?,
        currency: r.currency_id.trim().to_string(),
        discriminator,
        start_principal: r.start_principal_amt,
        outstanding_principal: r.current_principal_amt,
        accrued_interest: r.accrued_interest,
        day_count: DayCount::parse(&r.day_convention_cd)?,
        rate_spec,
        sub_rate_spec: sub_rate_spec(r)?,
        principal_rule: schedule_rule(
            &r.regular_payment_rule_start_dttm,
            &r.regular_payment_rule_period_cd,
            r.regular_payment_rule_day_num,
            "regular_payment_rule",
        )?,
        interest_payment_dates: opt(&r.interest_payment, "interest_payment", date_list)?
            .unwrap_or_default(),
        principal_payments: opt(&r.principal_payment, "principal_payment", dated_pairs)?
            .unwrap_or_default()
            .into_iter()
            .map(|(date, amount)| PrincipalPayment { date, amount })
            .collect(),
        product: non_empty(&r.product).map(String::from),
        behavior_model,
        prepayment,
        merge_final_stub: r.one_last_payment_flg != Some(0),
        capitalize_interest: r.capitalization_flg == Some(1),
        warnings,
    };
    crate::domain::validation::normalize_deal(&deal)
}

pub fn parse_deals(path: &Path) -> Result<Vec<Deal>> {
    let mut deals = Vec::new();
    for_each_deal_chunk(path, usize::MAX, |mut chunk| {
        deals.append(&mut chunk);
        Ok(())
    })?;
    Ok(deals)
}

pub fn for_each_deal_chunk(
    path: &Path,
    chunk_size: usize,
    mut consume: impl FnMut(Vec<Deal>) -> Result<()>,
) -> Result<()> {
    if chunk_size == 0 {
        bail!("chunk size must be greater than zero");
    }
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b';')
        .trim(csv::Trim::All)
        .from_path(path)
        .map_err(|e| Error::new(format!("{}: {e}", path.display())))?;

    let mut deals = Vec::with_capacity(chunk_size.min(100_000));
    let mut seen = HashSet::new();
    for row in reader.deserialize::<DealRow>() {
        let row = row.map_err(|e| Error::new(format!("{}: {e}", path.display())))?;
        if !seen.insert(row.deal_id) {
            bail!("duplicate deal_id value: {}", row.deal_id);
        }
        deals.push(to_deal(&row).map_err(|e| e.context(format!("deal_id={}", row.deal_id)))?);
        if deals.len() == chunk_size {
            consume(std::mem::take(&mut deals))?;
            deals = Vec::with_capacity(chunk_size.min(100_000));
        }
    }
    if !deals.is_empty() {
        consume(deals)?;
    }
    Ok(())
}

/// Parses deals that arrive as in-memory records (for example from an HTTP
/// request) with the same column semantics as the CSV file: empty cells are
/// absent values, the header names the columns.
pub fn parse_deal_records(columns: &[String], rows: &[Vec<String>]) -> Result<Vec<Deal>> {
    let headers = csv::StringRecord::from(columns.iter().map(|c| c.trim()).collect::<Vec<_>>());
    let mut seen = HashSet::new();
    let mut deals = Vec::with_capacity(rows.len());
    for (index, values) in rows.iter().enumerate() {
        if values.len() != columns.len() {
            bail!(
                "record {index}: expected {} values, got {}",
                columns.len(),
                values.len()
            );
        }
        let record = csv::StringRecord::from(values.iter().map(|v| v.trim()).collect::<Vec<_>>());
        let row: DealRow = record
            .deserialize(Some(&headers))
            .map_err(|e| Error::new(format!("record {index}: {e}")))?;
        if !seen.insert(row.deal_id) {
            bail!("duplicate deal_id value: {}", row.deal_id);
        }
        deals.push(to_deal(&row).map_err(|e| e.context(format!("deal_id={}", row.deal_id)))?);
    }
    Ok(deals)
}

/// A deal row that could not be turned into a deal.
#[derive(Clone, Debug)]
pub struct RejectedRow {
    /// 1-based position of the record within the batch (0 = not tied to one record).
    pub line: usize,
    pub deal_id: Option<i64>,
    pub error: String,
}

/// Result of parsing one batch of deal records.
#[derive(Debug, Default)]
pub struct DealBatch {
    pub deals: Vec<Deal>,
    /// Rows skipped by the currency filter.
    pub skipped: usize,
    pub rejected: Vec<RejectedRow>,
}

/// Parses a batch of in-memory deal records (columns as in `deals.csv`, empty cell = absent).
/// Rows are parsed in parallel on `threads` threads; a bad row is reported in `rejected`
/// and does not fail the batch. With `currency` set, rows of other currencies are skipped.
pub fn parse_deal_batch(
    columns: &[String],
    rows: &[Vec<String>],
    currency: Option<&str>,
    threads: usize,
) -> Result<DealBatch> {
    if !columns.iter().any(|c| c.trim() == "deal_id") {
        bail!("deal records have no deal_id field");
    }
    let headers = csv::StringRecord::from(columns.iter().map(|c| c.trim()).collect::<Vec<_>>());
    let currency_col = columns.iter().position(|c| c.trim() == "currency_id");
    let id_col = columns.iter().position(|c| c.trim() == "deal_id");

    let one = |line: usize,
               values: &Vec<String>|
     -> std::result::Result<Option<Deal>, RejectedRow> {
        if values.len() != columns.len() {
            return Err(RejectedRow {
                line,
                deal_id: None,
                error: format!("expected {} values, got {}", columns.len(), values.len()),
            });
        }
        if let Some(want) = currency {
            let have = currency_col.map(|c| values[c].trim()).unwrap_or("");
            if !have.eq_ignore_ascii_case(want) {
                return Ok(None);
            }
        }
        let record = csv::StringRecord::from(values.iter().map(|v| v.trim()).collect::<Vec<_>>());
        let row: DealRow = record
            .deserialize(Some(&headers))
            .map_err(|e| RejectedRow {
                line,
                deal_id: id_col.and_then(|c| values[c].parse().ok()),
                error: e.to_string(),
            })?;
        to_deal(&row).map(Some).map_err(|e| RejectedRow {
            line,
            deal_id: Some(row.deal_id),
            error: e.to_string(),
        })
    };

    let threads = threads.clamp(1, rows.len().max(1));
    let chunk = rows.len().div_ceil(threads).max(1);
    let parts: Vec<Vec<std::result::Result<Option<Deal>, RejectedRow>>> = if threads == 1 {
        vec![rows
            .iter()
            .enumerate()
            .map(|(i, r)| one(i + 1, r))
            .collect()]
    } else {
        std::thread::scope(|s| {
            let handles: Vec<_> = rows
                .chunks(chunk)
                .enumerate()
                .map(|(k, part)| {
                    let one = &one;
                    s.spawn(move || {
                        part.iter()
                            .enumerate()
                            .map(|(i, r)| one(k * chunk + i + 1, r))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("deal parser worker panicked"))
                .collect()
        })
    };

    let mut batch = DealBatch {
        deals: Vec::with_capacity(rows.len()),
        ..Default::default()
    };
    for item in parts.into_iter().flatten() {
        match item {
            Ok(Some(deal)) => batch.deals.push(deal),
            Ok(None) => batch.skipped += 1,
            Err(r) => batch.rejected.push(r),
        }
    }
    Ok(batch)
}

/// Streaming CLI input with the same per-row isolation as portfolio uploads.
pub fn for_each_deal_batch(
    path: &Path,
    chunk_size: usize,
    mut consume: impl FnMut(DealBatch) -> Result<()>,
) -> Result<()> {
    if chunk_size == 0 {
        bail!("chunk size must be greater than zero");
    }
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b';')
        .trim(csv::Trim::All)
        .from_path(path)
        .map_err(|e| Error::new(format!("{}: {e}", path.display())))?;
    let columns: Vec<String> = reader
        .headers()
        .map_err(|e| Error::new(e.to_string()))?
        .iter()
        .map(String::from)
        .collect();
    if !columns.iter().any(|c| c == "deal_id") {
        bail!("deal records have no deal_id field");
    }
    let mut seen = HashSet::new();
    let mut rows = Vec::with_capacity(chunk_size.min(100_000));
    let mut lines = Vec::new();
    let mut malformed = Vec::new();
    let mut flush = |rows: &mut Vec<Vec<String>>,
                     lines: &mut Vec<usize>,
                     malformed: &mut Vec<RejectedRow>|
     -> Result<()> {
        let mut batch = parse_deal_batch(&columns, rows, None, 1)?;
        for r in &mut batch.rejected {
            r.line = lines[r.line - 1];
        }
        batch.rejected.append(malformed);
        batch.deals.retain(|deal| {
            if seen.insert(deal.deal_id) {
                true
            } else {
                batch.rejected.push(RejectedRow {
                    line: 0,
                    deal_id: Some(deal.deal_id),
                    error: "duplicate deal_id".into(),
                });
                false
            }
        });
        rows.clear();
        lines.clear();
        consume(batch)
    };
    for (index, record) in reader.records().enumerate() {
        match record {
            Err(e) => malformed.push(RejectedRow {
                line: index + 1,
                deal_id: None,
                error: e.to_string(),
            }),
            Ok(record) => {
                rows.push(record.iter().map(String::from).collect());
                lines.push(index + 1);
            }
        }
        if rows.len() + malformed.len() >= chunk_size {
            flush(&mut rows, &mut lines, &mut malformed)?;
        }
    }
    if !rows.is_empty() || !malformed.is_empty() {
        flush(&mut rows, &mut lines, &mut malformed)?;
    }
    Ok(())
}
