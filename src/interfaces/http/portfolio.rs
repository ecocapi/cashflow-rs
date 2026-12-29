//! Portfolio endpoints: upload deals in JSON batches once, then value them many times.
//!
//! ```text
//! POST   /api/v1/portfolios                     {indicators?, act_act_as_365?, prepayment?, keep_cashflows?} -> 201 {id}
//! POST   /api/v1/portfolios/{id}/deals          {deals: [...], currency?, group?}   -> upload report
//! POST   /api/v1/portfolios/{id}/seal           {dates: [...]}                      -> base schedules, balances, `cashflows` id
//! POST   /api/v1/portfolios/{id}/valuations     {as_of, curve_sets, scenarios?, sample_ids?, only_ids?, keep?}
//!        (a curve set may give `curve_date` instead of `curves`: the calculator then takes
//!        base and scenario curves of that date from the curve service)
//! GET    /api/v1/portfolios/{id}/movers?from=&to=&n=
//! GET    /api/v1/portfolios/{id}
//! DELETE /api/v1/portfolios/{id}
//! ```

use super::dto::{records_to_table, CurvePointDto, IndicatorDto, PrepaymentDto};
use super::router::{
    curve_service, invalid, merged_indicators, prepayment_policy, upstream, ApiError, AppState,
};
use crate::application::portfolio::{
    BehaviourStats, CurveSetTables, DealError, Portfolio, ValuationQuery,
};
use crate::domain::cashflow::CalcConfig;
use crate::domain::curves::{Compounding, CurvePoint, ZeroCurve};
use crate::domain::dates::{parse_date, Date};
use crate::domain::error::{Error, Result};
use crate::infrastructure::csv_deals::{parse_deal_batch, RejectedRow};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

const CURVE_TYPE: &str = "API";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePortfolioRequest {
    #[serde(default)]
    pub indicators: Vec<IndicatorDto>,
    #[serde(default)]
    pub act_act_as_365: bool,
    #[serde(default)]
    pub prepayment: Option<PrepaymentDto>,
    /// Keep the cash flows in the store after the portfolio is gone (default). Turn off for
    /// intermediate portfolios nobody will look at.
    #[serde(default)]
    pub keep_cashflows: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadRequest {
    /// Deal records with the columns of `deals.csv`; absent and empty fields are the same.
    pub deals: Vec<Map<String, Value>>,
    /// Keep only deals of this currency; the others are counted as skipped.
    #[serde(default)]
    pub currency: Option<String>,
    /// Name for the deals of this request (several requests may share it): valuations then
    /// return separate totals for every name.
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealRequest {
    /// Report dates the portfolio will be rolled to (more can be added later).
    #[serde(default)]
    pub dates: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetCurveDto {
    pub scenario: String,
    #[serde(default = "rub")]
    pub currency: String,
    #[serde(default)]
    pub compounding: Option<String>,
    pub points: Vec<CurvePointDto>,
}

fn rub() -> String {
    "RUB".into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveSetDto {
    pub name: String,
    #[serde(default)]
    pub curves: Vec<SetCurveDto>,
    /// Instead of `curves`: take base and IRRBB scenario curves of this date from the curve service.
    #[serde(default)]
    pub curve_date: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioValuationRequest {
    /// Valuation date; deals are rolled to it along their schedules.
    pub as_of: String,
    /// One or more curve sets (e.g. Shapley coalitions); each needs a curve per scenario.
    pub curve_sets: Vec<CurveSetDto>,
    #[serde(default)]
    pub scenarios: Option<Vec<String>>,
    /// Return per-deal values (first curve set) for these deals.
    #[serde(default)]
    pub sample_ids: Vec<i64>,
    /// Value only these deals; per-deal values come back for every set.
    #[serde(default)]
    pub only_ids: Option<Vec<i64>>,
    /// Keep per-deal base NPV under this key for `movers`.
    #[serde(default)]
    pub keep: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MoversQuery {
    pub from: String,
    pub to: String,
    #[serde(default = "ten")]
    pub n: usize,
}

fn ten() -> usize {
    10
}

#[derive(Debug, Serialize)]
pub struct RejectedDto {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deal_id: Option<i64>,
    pub error: String,
}

impl From<&RejectedRow> for RejectedDto {
    fn from(r: &RejectedRow) -> Self {
        Self {
            index: r.line,
            deal_id: r.deal_id,
            error: r.error.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DealErrorDto {
    pub deal_id: i64,
    pub error: String,
}

impl From<&DealError> for DealErrorDto {
    fn from(e: &DealError) -> Self {
        Self {
            deal_id: e.deal_id,
            error: e.error.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SetTotalsDto {
    pub name: String,
    pub npv: BTreeMap<String, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta_npv: Option<BTreeMap<String, f64>>,
}

#[derive(Debug, Serialize)]
pub struct GroupTotalsDto {
    pub name: String,
    pub valued: usize,
    pub sets: Vec<SetTotalsDto>,
}

#[derive(Debug, Serialize)]
pub struct DealValuesDto {
    pub deal_id: i64,
    pub outstanding: f64,
    /// One map per curve set (only the first set unless `only_ids` was used).
    pub npv: Vec<BTreeMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta_npv: Option<Vec<BTreeMap<String, f64>>>,
}

pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, ApiError> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            e.to_string(),
        )
    })?
}

fn find(state: &AppState, id: &str) -> std::result::Result<Arc<Portfolio>, ApiError> {
    state.portfolios.get(id).ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("portfolio {id} not found"),
        )
    })
}

pub async fn create(
    State(state): State<AppState>,
    body: Option<Json<CreatePortfolioRequest>>,
) -> std::result::Result<impl IntoResponse, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let indicators = merged_indicators(&state, &req.indicators)?;
    let cfg = CalcConfig {
        act_act_as_365: req.act_act_as_365,
        prepayment: prepayment_policy(&state, req.prepayment.as_ref())?,
    };
    let p = state.portfolios.create_with(
        cfg,
        indicators,
        state.threads,
        req.keep_cashflows.unwrap_or(true),
    );
    Ok((StatusCode::CREATED, Json(serde_json::json!({"id": p.id}))))
}

pub async fn info(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    let p = find(&state, &id)?;
    Ok(Json(serde_json::json!({
        "id": p.id,
        "deals": p.deal_count(),
        "sealed": p.is_sealed(),
        "behaviour": behaviour_json(&p.behaviour()),
    })))
}

pub async fn remove(State(state): State<AppState>, Path(id): Path<String>) -> StatusCode {
    if state.portfolios.remove(&id) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

pub async fn upload(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UploadRequest>,
) -> std::result::Result<Json<Value>, ApiError> {
    let p = find(&state, &id)?;
    blocking(move || {
        let (columns, rows) = records_to_table(&req.deals);
        let currency = req
            .currency
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let batch = parse_deal_batch(&columns, &rows, currency, p.threads()).map_err(invalid)?;
        let r = p
            .upload_group(batch, req.group.as_deref())
            .map_err(conflict)?;
        Ok(Json(serde_json::json!({
            "accepted": r.accepted,
            "skipped": r.skipped,
            "rejected_total": r.rejected_total,
            "rejected": r.rejected.iter().map(RejectedDto::from).collect::<Vec<_>>(),
            "total": r.total,
            "warnings": r.warnings,
            "warnings_total": r.warnings_total,
        })))
    })
    .await
}

fn conflict(e: Error) -> ApiError {
    ApiError(StatusCode::CONFLICT, "conflict", e.to_string())
}

fn dates(list: &[String]) -> Result<Vec<Date>> {
    list.iter().map(|d| parse_date(d)).collect()
}

pub async fn seal(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<SealRequest>>,
) -> std::result::Result<Json<Value>, ApiError> {
    let p = find(&state, &id)?;
    let req_dates = body.map(|Json(b)| b.dates).unwrap_or_default();
    blocking(move || {
        let dates = dates(&req_dates).map_err(invalid)?;
        let r = p.seal(&dates).map_err(conflict)?;
        Ok(Json(serde_json::json!({
            "deals": r.deals,
            "valid": r.valid,
            "failed_total": r.failed_total,
            "failures": r.failures.iter().map(DealErrorDto::from).collect::<Vec<_>>(),
            "report_dates": r.report_dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(),
            "rejected_total": r.rejected_total,
            "rejected": r.rejected.iter().map(RejectedDto::from).collect::<Vec<_>>(),
            "behaviour": behaviour_json(&p.behaviour()),
            "cashflows": r.cashflows,
            "cashflows_reused": r.reused,
            "elapsed_ms": r.elapsed.as_secs_f64() * 1e3,
            "warnings": r.warnings,
            "warnings_total": r.warnings_total,
        })))
    })
    .await
}

fn behaviour_json(b: &BehaviourStats) -> Value {
    serde_json::json!({
        "prepayment": {
            "enabled": b.prepayment_enabled,
            "deals": b.prepaying,
            "by_model": b.by_model.iter().map(|(k, (n, cpr))| (k.clone(), serde_json::json!({"deals": n, "cpr": cpr}))).collect::<serde_json::Map<_, _>>(),
            "unknown_models": b.unknown_models,
            "deal_settings": b.own_settings,
        },
        "subsidy": {"deals": b.subsidised, "principal": b.subsidised_principal},
    })
}

/// Replaces `curve_date` sets by the curve service's curves of that date.
fn resolve_service_curves(
    state: &AppState,
    req: &mut PortfolioValuationRequest,
) -> std::result::Result<(), ApiError> {
    for set in &mut req.curve_sets {
        let Some(date) = set.curve_date.take() else {
            continue;
        };
        if !set.curves.is_empty() {
            return Err(invalid(Error::new(format!(
                "curve set {:?}: pass either curves or curve_date",
                set.name
            ))));
        }
        parse_date(&date).map_err(invalid)?;
        let (_, curves) = curve_service(state)?.curves(&date).map_err(upstream)?;
        set.curves = curves
            .into_iter()
            .map(|c| SetCurveDto {
                scenario: c.scenario,
                currency: "RUB".into(),
                compounding: Some("annual".into()),
                points: c
                    .points
                    .into_iter()
                    .map(|(tenor_days, zero_rate_percent)| CurvePointDto {
                        tenor_days,
                        zero_rate_percent,
                    })
                    .collect(),
            })
            .collect();
    }
    Ok(())
}

fn scenario_list(req: &PortfolioValuationRequest) -> Vec<String> {
    match &req.scenarios {
        Some(list) if !list.is_empty() => {
            list.iter().map(|s| s.trim().to_ascii_uppercase()).collect()
        }
        _ => {
            let mut seen: Vec<String> = Vec::new();
            for c in req.curve_sets.iter().flat_map(|s| &s.curves) {
                let s = c.scenario.trim().to_ascii_uppercase();
                if !seen.contains(&s) {
                    seen.push(s);
                }
            }
            seen
        }
    }
}

fn build_query(p: &Portfolio, req: PortfolioValuationRequest) -> Result<ValuationQuery> {
    let as_of = parse_date(&req.as_of)?;
    let scenarios = scenario_list(&req);
    if scenarios.is_empty() {
        return Err(Error::new("no scenarios to value"));
    }
    let max_days = p.horizon_days(as_of)?;
    let mut sets = Vec::with_capacity(req.curve_sets.len());
    for set in req.curve_sets {
        let mut curves = Vec::with_capacity(set.curves.len());
        for c in set.curves {
            let compounding = match &c.compounding {
                Some(v) => Compounding::parse(v)?,
                None => Compounding::Continuous,
            };
            let points = c
                .points
                .iter()
                .map(|x| CurvePoint {
                    tenor_days: x.tenor_days,
                    zero_rate: x.zero_rate_percent / 100.0,
                })
                .collect();
            curves.push(ZeroCurve::new_named(
                CURVE_TYPE,
                as_of,
                &c.currency,
                &c.scenario,
                points,
                compounding,
            )?);
        }
        sets.push(CurveSetTables::new(set.name, curves, &scenarios, max_days)?);
    }
    Ok(ValuationQuery {
        as_of,
        sets,
        scenarios,
        sample: req.sample_ids.into_iter().collect::<HashSet<_>>(),
        only: req.only_ids.map(|v| v.into_iter().collect()),
        keep: req.keep.filter(|k| !k.trim().is_empty()),
    })
}

pub async fn valuations(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut req): Json<PortfolioValuationRequest>,
) -> std::result::Result<Json<Value>, ApiError> {
    let p = find(&state, &id)?;
    blocking(move || {
        resolve_service_curves(&state, &mut req)?;
        let q = build_query(&p, req).map_err(invalid)?;
        let out = p.value(&q).map_err(invalid)?;
        let scen = &q.scenarios;
        let as_map = |v: &[f64]| {
            scen.iter()
                .cloned()
                .zip(v.iter().copied())
                .collect::<BTreeMap<_, _>>()
        };
        let base = scen.iter().position(|name| name == "BASE");
        let delta_map = |values: &[f64], base: usize| {
            scen.iter()
                .cloned()
                .zip(values.iter().map(|npv| npv - values[base]))
                .collect::<BTreeMap<_, _>>()
        };
        let set_totals = |totals: &[Vec<f64>], valued: usize| -> Vec<SetTotalsDto> {
            q.sets
                .iter()
                .zip(totals)
                .map(|(s, t)| SetTotalsDto {
                    name: s.name.clone(),
                    npv: as_map(t),
                    delta_npv: base.filter(|_| valued > 0).map(|i| delta_map(t, i)),
                })
                .collect()
        };
        let groups: Vec<GroupTotalsDto> = out
            .groups
            .iter()
            .map(|g| GroupTotalsDto {
                name: g.name.clone(),
                valued: g.valued,
                sets: set_totals(&g.totals, g.valued),
            })
            .collect();
        let deals: Vec<DealValuesDto> = out
            .deals
            .iter()
            .map(|d| DealValuesDto {
                deal_id: d.deal_id,
                outstanding: d.outstanding,
                npv: d.npv.iter().map(|v| as_map(v)).collect(),
                delta_npv: base.map(|i| d.npv.iter().map(|v| delta_map(v, i)).collect()),
            })
            .collect();
        Ok(Json(serde_json::json!({
            "as_of": out.as_of.to_string(),
            "valued": out.valued,
            "matured": out.matured,
            "failed_total": out.failed_total,
            "failures": out.failures.iter().map(DealErrorDto::from).collect::<Vec<_>>(),
            "sets": set_totals(&out.totals, out.valued),
            "groups": groups,
            "deals": deals,
            "elapsed_ms": out.elapsed.as_secs_f64() * 1e3,
        })))
    })
    .await
}

pub async fn movers(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<MoversQuery>,
) -> std::result::Result<Json<Value>, ApiError> {
    let p = find(&state, &id)?;
    let list = p.movers(&q.from, &q.to, q.n.min(1000)).map_err(invalid)?;
    Ok(Json(serde_json::json!(list
        .iter()
        .map(|m| serde_json::json!({"deal_id": m.deal_id, "before": m.before, "after": m.after, "change": m.change}))
        .collect::<Vec<_>>())))
}
