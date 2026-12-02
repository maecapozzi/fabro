use std::sync::Arc;

use axum::routing::get;

use super::super::{AppState, IntoResponse, Json, Response, Router, State, StatusCode};
use crate::codex::{self, Settings, UnavailableReason};
use crate::principal_middleware::RequiredUser;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/integrations/codex/blocked",
        get(reconcile).post(reconcile),
    )
}

async fn reconcile(
    RequiredUser(user): RequiredUser,
    State(state): State<Arc<AppState>>,
) -> Response {
    if user.auth_method != fabro_types::AuthMethod::DevToken {
        return (
            StatusCode::OK,
            Json(codex::unavailable(UnavailableReason::LocalAuthRequired)),
        )
            .into_response();
    }
    let settings = Settings::from_lookup(|name| state.config_env_lookup(name));
    if !settings.enabled {
        return (
            StatusCode::OK,
            Json(codex::unavailable(UnavailableReason::Disabled)),
        )
            .into_response();
    }
    (StatusCode::OK, Json(codex::reconcile(&settings).await)).into_response()
}
