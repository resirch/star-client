use crate::db;
use crate::types::{
    DeregisterRequest, HealthResponse, HeartbeatRequest, QueryRequest, QueryResponse,
    RegisterRequest, RegisterResponse,
};
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use sqlx::SqlitePool;

pub async fn register(
    State(pool): State<SqlitePool>,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, StatusCode> {
    if req.puuid.is_empty() || req.puuid.len() > 128 {
        return Err(StatusCode::BAD_REQUEST);
    }

    let session_token = uuid::Uuid::new_v4().to_string();

    db::upsert_user(&pool, &req.puuid, &session_token, &req.client_version)
        .await
        .map_err(|e| {
            tracing::error!("Register failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let short_id: String = req.puuid.chars().take(8).collect();
    tracing::info!("Registered user: {}...", short_id);

    Ok(Json(RegisterResponse { session_token }))
}

pub async fn heartbeat(
    State(pool): State<SqlitePool>,
    Json(req): Json<HeartbeatRequest>,
) -> StatusCode {
    if req.session_token.is_empty() {
        return StatusCode::BAD_REQUEST;
    }

    match db::update_heartbeat(&pool, &req.session_token).await {
        Ok(true) => StatusCode::OK,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(e) => {
            tracing::error!("Heartbeat failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

pub async fn deregister(
    State(pool): State<SqlitePool>,
    Json(req): Json<DeregisterRequest>,
) -> StatusCode {
    if req.session_token.is_empty() {
        return StatusCode::BAD_REQUEST;
    }

    match db::deregister(&pool, &req.session_token).await {
        Ok(true) => {
            tracing::info!("Deregistered session");
            StatusCode::OK
        }
        Ok(false) => StatusCode::NOT_FOUND,
        Err(e) => {
            tracing::error!("Deregister failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

pub async fn query(
    State(pool): State<SqlitePool>,
    Json(req): Json<QueryRequest>,
) -> Result<Json<QueryResponse>, StatusCode> {
    if req.puuids.len() > 20 {
        return Err(StatusCode::BAD_REQUEST);
    }

    let star_users = db::query_star_users(&pool, &req.puuids)
        .await
        .map_err(|e| {
            tracing::error!("Query failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok(Json(QueryResponse { star_users }))
}

pub async fn health(State(pool): State<SqlitePool>) -> Json<HealthResponse> {
    let active = db::count_active_users(&pool).await.unwrap_or(0);
    Json(HealthResponse {
        status: "ok".into(),
        active_users: active,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_accepts_ids_with_multi_byte_characters() {
        // The log line only reads the ID while logging is on, as it is in production.
        let _logging = tracing::subscriber::set_default(
            tracing_subscriber::fmt().with_test_writer().finish(),
        );
        let db = std::env::temp_dir().join(format!("star-backend-test-{}.db", uuid::Uuid::new_v4()));
        let url = format!("sqlite:{}?mode=rwc", db.display());
        let pool = db::init_pool(&url).await.unwrap();

        // Byte 8 falls inside the last character.
        let request = RegisterRequest {
            puuid: "1234567\u{e9}".into(),
            client_version: "test".into(),
        };

        assert!(register(State(pool), Json(request)).await.is_ok());
    }
}
