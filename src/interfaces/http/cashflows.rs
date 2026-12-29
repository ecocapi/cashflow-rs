//! Stored cash flows, readable after the run that built them is over.
//!
//! ```text
//! GET /api/v1/cashflows/{id}                  -> portfolio payments by month
//! GET /api/v1/cashflows/{id}/deals/{deal_id}  -> payment schedule of one deal
//! ```
//! `id` is what `seal` returned as `cashflows`.

use super::portfolio::blocking;
use super::router::{ApiError, AppState};
use crate::application::schedules::{deal_rows, load_block, load_set, CashflowSet, CashflowStore};
use crate::domain::error::Error;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

type Reply = std::result::Result<Json<Value>, ApiError>;

fn store(state: &AppState) -> std::result::Result<&dyn CashflowStore, ApiError> {
    let store = state.portfolios.cashflows().map(|s| s.as_ref());
    store.ok_or_else(|| unavailable(Error::new("cash flows are not kept on this server")))
}

fn unavailable(e: Error) -> ApiError {
    ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "cashflows_unavailable",
        e.to_string(),
    )
}

fn gone() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "cashflows_not_stored",
        "these cash flows are no longer stored".into(),
    )
}

fn find(store: &dyn CashflowStore, id: &str) -> std::result::Result<CashflowSet, ApiError> {
    load_set(store, id).map_err(unavailable)?.ok_or_else(gone)
}

pub async fn portfolio(State(state): State<AppState>, Path(id): Path<String>) -> Reply {
    blocking(move || {
        let set = find(store(&state)?, &id)?;
        Ok(Json(json!({
            "id": set.id,
            "report_date": set.report_date,
            "deals": set.deals,
            "failed": set.failed,
            "outstanding": set.outstanding,
            "months": set.months,
        })))
    })
    .await
}

pub async fn deal(
    State(state): State<AppState>,
    Path((id, deal_id)): Path<(String, i64)>,
) -> Reply {
    blocking(move || {
        let store = store(&state)?;
        let set = find(store, &id)?;
        let missing = || {
            ApiError(
                StatusCode::NOT_FOUND,
                "deal_not_found",
                format!("deal {deal_id} is not in this portfolio"),
            )
        };
        let at = set.block_of(deal_id).ok_or_else(missing)?;
        let block = load_block(store, &at.key)
            .map_err(unavailable)?
            .ok_or_else(gone)?;
        let i = block.position(deal_id).ok_or_else(missing)?;
        if let Some(error) = block.failure(i) {
            return Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "deal_not_calculated",
                error.to_string(),
            ));
        }
        Ok(Json(json!({
            "deal_id": deal_id,
            "report_date": block.report_date(i).to_string(),
            "outstanding": block.outstanding(i),
            "payments": deal_rows(&block, i),
        })))
    })
    .await
}
