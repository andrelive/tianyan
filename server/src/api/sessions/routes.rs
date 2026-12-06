use std::sync::Arc;

use axum::{
    routing::{get, post, put},
    Router,
};

use crate::api::sessions::handlers::{
    archive_session, compress_session, delete_message, delete_session, get_session,
    get_session_messages, get_session_model, list_sessions, unarchive_session,
    update_session_model, update_session_title, update_session_workspace,
};
use crate::state::AppState;

/// 创建会话路由
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/sessions", get(list_sessions))
        .route("/sessions/{id}", get(get_session).delete(delete_session))
        .route("/sessions/{id}/messages", get(get_session_messages))
        .route("/sessions/{id}/messages/delete", post(delete_message))
        // ADR-061：归档（POST）/ 取消归档（DELETE）——同一资源路径的两种状态变更
        .route(
            "/sessions/{id}/archive",
            post(archive_session).delete(unarchive_session),
        )
        .route("/sessions/{id}/title", post(update_session_title))
        .route("/sessions/{id}/workspace", put(update_session_workspace))
        .route(
            "/sessions/{id}/model",
            get(get_session_model).put(update_session_model),
        )
        .route("/sessions/{id}/compress", post(compress_session))
}
