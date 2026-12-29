use super::dto::{
    deal_dto, records_to_table, CurveDto, CurvePointDto, ErrorDto, IndicatorDto, PrepaymentDto,
    ScenarioTotalDto, ValuationRequest, ValuationResponse,
};
use super::{cashflows, portfolio};
use crate::application::portfolio::PortfolioStore;
use crate::application::valuation::{scenario_totals, ValuationService};
use crate::domain::cashflow::CalcConfig;
use crate::domain::curves::{Compounding, CurvePoint, CurveSet, ZeroCurve};
use crate::domain::dates::parse_date;
use crate::domain::error::{Error, Result};
use crate::domain::indicators::IndicatorHistory;
use crate::domain::prepayment::PrepaymentPolicy;
use crate::infrastructure::csv_deals::parse_deal_batch;
use crate::infrastructure::curve_service::CurveService;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

const CURVE_TYPE: &str = "API";
const MAX_BODY: usize = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub indicators: Arc<IndicatorHistory>,
    pub threads: usize,
    pub portfolios: Arc<PortfolioStore>,
    /// Prepayment used when a request does not say (`None`: contractual schedules).
    pub prepayment: Option<Arc<PrepaymentPolicy>>,
    /// Curve service for requests that ask for its curves.
    pub curve_service: Option<Arc<CurveService>>,
}

/// Prepayment policy of a request: its own settings, or the server default.
pub fn prepayment_policy(
    state: &AppState,
    req: Option<&PrepaymentDto>,
) -> std::result::Result<Option<Arc<PrepaymentPolicy>>, ApiError> {
    match req {
        None => Ok(state.prepayment.clone()),
        Some(p) if !p.enabled => Ok(None),
        Some(p) => {
            let policy =
                PrepaymentPolicy::standard().with_rates(p.rates.iter().map(|(k, v)| (k, *v)));
            policy.validate().map_err(invalid)?;
            Ok(Some(Arc::new(policy)))
        }
    }
}

pub fn curve_service(state: &AppState) -> std::result::Result<&CurveService, ApiError> {
    state.curve_service.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "curve_service_unconfigured",
            "the calculator has no curve service (set CFCALC_CURVES_URL)".into(),
        )
    })
}

pub fn upstream(e: Error) -> ApiError {
    ApiError(
        StatusCode::BAD_GATEWAY,
        "curve_service_error",
        e.to_string(),
    )
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/valuations", post(valuations))
        .route("/api/v1/curves/{date}", get(curves_on))
        .route("/api/v1/prepayment", get(prepayment_defaults))
        .route("/api/v1/portfolios", post(portfolio::create))
        .route(
            "/api/v1/portfolios/{id}",
            get(portfolio::info).delete(portfolio::remove),
        )
        .route("/api/v1/portfolios/{id}/deals", post(portfolio::upload))
        .route("/api/v1/portfolios/{id}/seal", post(portfolio::seal))
        .route(
            "/api/v1/portfolios/{id}/valuations",
            post(portfolio::valuations),
        )
        .route("/api/v1/portfolios/{id}/movers", get(portfolio::movers))
        .route("/api/v1/cashflows/{id}", get(cashflows::portfolio))
        .route(
            "/api/v1/cashflows/{id}/deals/{deal_id}",
            get(cashflows::deal),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "service": "cashflow-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "curve_service": state.curve_service.as_ref().map(|c| c.base_url().to_string()),
        "prepayment_default": state.prepayment.is_some(),
        "cashflow_store": state.portfolios.cashflows().is_some(),
    }))
}

/// Curves of the curve service for a date, in the calculator's own format.
async fn curves_on(
    State(state): State<AppState>,
    axum::extract::Path(date): axum::extract::Path<String>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    parse_date(&date).map_err(invalid)?;
    let service = curve_service(&state)?.clone();
    let (trade_date, curves) = tokio::task::spawn_blocking(move || service.curves(&date))
        .await
        .map_err(|e| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                e.to_string(),
            )
        })?
        .map_err(upstream)?;
    Ok(Json(json!({
        "trade_date": trade_date,
        "compounding": "annual",
        "curves": curves.iter().map(|c| json!({
            "scenario": c.scenario,
            "points": c.points.iter().map(|(d, r)| json!({"tenor_days": d, "zero_rate_percent": r})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })))
}

/// Standard prepayment rates and whether they apply by default.
async fn prepayment_defaults(State(state): State<AppState>) -> Json<serde_json::Value> {
    let policy = state
        .prepayment
        .as_deref()
        .cloned()
        .unwrap_or_else(PrepaymentPolicy::standard);
    Json(json!({
        "default_enabled": state.prepayment.is_some(),
        "rates": policy.rates(),
        "max_cpr": crate::domain::prepayment::max_annual_cpr(),
    }))
}

pub struct ApiError(pub StatusCode, pub &'static str, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(ErrorDto {
                code: self.1,
                message: self.2,
            }),
        )
            .into_response()
    }
}

pub fn invalid(e: Error) -> ApiError {
    ApiError(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_error",
        e.to_string(),
    )
}

async fn valuations(
    State(state): State<AppState>,
    Json(req): Json<ValuationRequest>,
) -> std::result::Result<Json<ValuationResponse>, ApiError> {
    tokio::task::spawn_blocking(move || value(state, req))
        .await
        .map_err(|e| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                e.to_string(),
            )
        })?
        .map(Json)
}

fn build_curves(req: &ValuationRequest) -> Result<CurveSet> {
    let mut curves = Vec::with_capacity(req.curves.len());
    for c in &req.curves {
        let compounding = match &c.compounding {
            Some(v) => Compounding::parse(v)?,
            None => Compounding::Continuous,
        };
        let points = c
            .points
            .iter()
            .map(|p| CurvePoint {
                tenor_days: p.tenor_days,
                zero_rate: p.zero_rate_percent / 100.0,
            })
            .collect();
        curves.push(ZeroCurve::new_named(
            CURVE_TYPE,
            parse_date(&c.curve_date)?,
            &c.currency,
            &c.scenario,
            points,
            compounding,
        )?);
    }
    CurveSet::from_curves(curves)
}

fn value(
    state: AppState,
    mut req: ValuationRequest,
) -> std::result::Result<ValuationResponse, ApiError> {
    let started = Instant::now();
    if req.deals.is_empty() {
        return Err(invalid(Error::new("deals must not be empty")));
    }
    let indicators = merged_indicators(&state, &req.indicators)?;
    let (columns, rows) = records_to_table(&req.deals);
    let batch = parse_deal_batch(&columns, &rows, None, state.threads).map_err(invalid)?;
    let rejected = batch.rejected;
    let mut seen = std::collections::HashSet::new();
    let mut rejected = rejected;
    let mut deals = Vec::new();
    for deal in batch.deals {
        if seen.insert(deal.deal_id) {
            deals.push(deal);
        } else {
            rejected.push(crate::infrastructure::csv_deals::RejectedRow {
                line: 0,
                deal_id: Some(deal.deal_id),
                error: "duplicate deal_id".into(),
            });
        }
    }
    if req.curves_from_service {
        if !req.curves.is_empty() {
            return Err(invalid(Error::new(
                "pass either curves or curves_from_service, not both",
            )));
        }
        let service = curve_service(&state)?;
        let dates: BTreeSet<_> = deals.iter().map(|d| d.report_date).collect();
        for date in dates {
            let (_, curves) = service.curves(&date.to_string()).map_err(upstream)?;
            for c in curves {
                req.curves.push(CurveDto {
                    scenario: c.scenario,
                    curve_date: date.to_string(),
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
                });
            }
        }
    }
    if req.curves.is_empty() {
        return Err(invalid(Error::new("curves must not be empty")));
    }
    let curves = build_curves(&req).map_err(invalid)?;
    let scenarios: Vec<String> = match &req.scenarios {
        Some(list) if !list.is_empty() => {
            list.iter().map(|s| s.trim().to_ascii_uppercase()).collect()
        }
        _ => {
            let mut seen = Vec::new();
            for c in &req.curves {
                let s = c.scenario.trim().to_ascii_uppercase();
                if !seen.contains(&s) {
                    seen.push(s);
                }
            }
            seen
        }
    };
    let cfg = CalcConfig {
        act_act_as_365: req.act_act_as_365,
        prepayment: prepayment_policy(&state, req.prepayment.as_ref())?,
    };
    let service = ValuationService::new(indicators.as_ref(), &curves, cfg, state.threads);
    let valuations = service.value(&deals, CURVE_TYPE, &scenarios);
    let mut totals = scenario_totals(&valuations, &scenarios);
    for total in &mut totals {
        total.failed += rejected.len();
    }
    let base = scenarios.iter().position(|name| name == "BASE");
    let scenarios_out = totals
        .iter()
        .enumerate()
        .map(|(i, total)| {
            let mut row = ScenarioTotalDto::from(total);
            if let Some(base) = base {
                // Scenario totals can include different successful deals. Compare matched deals only.
                let (n, delta) = valuations
                    .iter()
                    .filter_map(|deal| {
                        let b = deal.scenarios[base].as_ref().ok()?;
                        let s = deal.scenarios[i].as_ref().ok()?;
                        Some(s.summary.npv - b.summary.npv)
                    })
                    .fold((0, 0.0), |(n, sum), delta| (n + 1, sum + delta));
                if n > 0 {
                    row.delta_npv = Some(delta);
                    row.delta_npv_deals = Some(n);
                }
            }
            row
        })
        .collect();
    Ok(ValuationResponse {
        scenarios: scenarios_out,
        deals: valuations
            .iter()
            .map(|v| deal_dto(v, &scenarios, req.include_cashflows))
            .collect(),
        deal_count: req.deals.len(),
        rejected_total: rejected.len(),
        rejected: rejected
            .iter()
            .map(super::portfolio::RejectedDto::from)
            .collect(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1e3,
    })
}

pub fn merged_indicators(
    state: &AppState,
    extra: &[IndicatorDto],
) -> std::result::Result<Arc<IndicatorHistory>, ApiError> {
    if extra.is_empty() {
        return Ok(state.indicators.clone());
    }
    let mut merged = (*state.indicators).clone();
    for ind in extra {
        let points = ind
            .points
            .iter()
            .map(|p| Ok((parse_date(&p.effective_date)?, p.rate_percent / 100.0)))
            .collect::<Result<Vec<_>>>()
            .map_err(invalid)?;
        if let Some(date) = &ind.forecast_as_of {
            let as_of = parse_date(date).map_err(invalid)?;
            merged
                .insert_forecast(&ind.code, as_of, points)
                .map_err(invalid)?;
        } else {
            merged.insert(&ind.code, points).map_err(invalid)?;
        }
    }
    Ok(Arc::new(merged))
}
