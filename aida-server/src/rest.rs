// trace:FR-0227 | ai:claude:high
//! REST API implementation for AIDA requirements management
//!
//! Provides JSON-based REST endpoints that mirror the gRPC service.
//! Supports multi-project via X-Project header.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post, put},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::convert::*;
use crate::projects::ProjectManager;
use crate::proto;
use crate::service::ServerState;
use crate::web_auth::{extract_token, AuthenticatedUser, OidcError, OidcUserInfo, WebAuthState};
use aida_core::models::{self, QueueEntry};

/// Application state containing the ProjectManager
pub struct AppState {
    pub project_manager: Arc<ProjectManager>,
}

/// Create the REST API router
pub fn create_rest_router(project_manager: Arc<ProjectManager>) -> Router {
    let state = Arc::new(AppState { project_manager });

    Router::new()
        // Project management (no X-Project header required)
        .route("/api/projects", get(list_projects))
        .route("/api/projects", post(create_project))
        .route("/api/projects/:name", get(get_project))
        .route("/api/projects/:name", delete(delete_project))
        // Server status
        .route("/api/status", get(get_status))
        .route("/api/ping", get(ping))
        // Store operations (require X-Project header)
        .route("/api/store", get(get_store))
        .route("/api/store/metadata", get(get_store_metadata))
        // Requirements CRUD (require X-Project header)
        .route("/api/requirements", get(list_requirements))
        .route("/api/requirements", post(create_requirement))
        .route("/api/requirements/:id", get(get_requirement))
        .route("/api/requirements/:id", put(update_requirement))
        .route("/api/requirements/:id", delete(delete_requirement))
        // Comments
        .route("/api/requirements/:id/comments", post(add_comment))
        // Search
        .route("/api/search", get(search_requirements))
        // New V2 API routes
        .route("/api/v2/auth/config", get(auth_config))
        .route("/api/v2/auth/login", post(auth_login))
        .route("/api/v2/auth/oidc/start", get(auth_oidc_start))
        .route("/api/v2/auth/oidc/callback", get(auth_oidc_callback))
        .route("/api/v2/auth/me", get(auth_me))
        .route("/api/v2/auth/logout", post(auth_logout))
        .route("/api/v2/auth/pin", put(auth_set_pin))
        .route("/api/v2/auth/register", post(auth_register))
        .route("/api/v2/users", get(list_users))
        .route("/api/v2/requirements", get(list_requirements_v2))
        // Team dashboard (read-only) — trace:STORY-648
        .route("/api/v2/team", get(get_team))
        .route("/api/v2/coordination", get(get_coordination))
        // Team dashboard write endpoints — trace:STORY-650
        .route("/api/v2/requirements/:id/assignee", put(set_assignee))
        .route("/api/v2/team/:user/role", put(set_team_role))
        .with_state(state)
}

/// Legacy router for backwards compatibility (single project mode)
pub fn create_rest_router_legacy(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/api/status", get(get_status_legacy))
        .route("/api/ping", get(ping_legacy))
        .route("/api/store", get(get_store_legacy))
        .route("/api/store/metadata", get(get_store_metadata_legacy))
        .route("/api/requirements", get(list_requirements_legacy))
        .route("/api/requirements", post(create_requirement_legacy))
        .route("/api/requirements/:id", get(get_requirement_legacy))
        .route("/api/requirements/:id", put(update_requirement_legacy))
        .route("/api/requirements/:id", delete(delete_requirement_legacy))
        .route("/api/requirements/:id/comments", post(add_comment_legacy))
        .route("/api/search", get(search_requirements_legacy))
        // V2 API routes (native JSON matching TypeScript types)
        .route("/api/v2/auth/config", get(auth_config_legacy))
        .route("/api/v2/auth/login", post(auth_login_legacy))
        .route("/api/v2/auth/oidc/start", get(auth_oidc_start_legacy))
        .route("/api/v2/auth/oidc/callback", get(auth_oidc_callback_legacy))
        .route("/api/v2/auth/me", get(auth_me))
        .route("/api/v2/auth/logout", post(auth_logout))
        .route("/api/v2/auth/pin", put(auth_set_pin_legacy))
        .route("/api/v2/auth/register", post(auth_register_legacy))
        .route("/api/v2/requirements", get(list_requirements_v2_legacy))
        .route("/api/v2/requirements", post(create_requirement_v2_legacy))
        .route("/api/v2/requirements/:id", get(get_requirement_v2_legacy))
        .route(
            "/api/v2/requirements/:id",
            put(update_requirement_v2_legacy),
        )
        .route("/api/v2/search", get(search_requirements_v2_legacy))
        // Sprint assignment endpoints
        .route("/api/v2/requirements/:id/sprint", put(assign_sprint_legacy))
        .route(
            "/api/v2/requirements/:id/sprint",
            delete(remove_sprint_legacy),
        )
        // Skills browser endpoints
        .route("/api/v2/skills", get(list_skills))
        .route("/api/v2/skills/:name", get(get_skill))
        .route("/api/v2/skills/:name", put(update_skill))
        // Docs browser endpoints
        .route("/api/v2/docs", get(list_docs))
        .route("/api/v2/docs/*path", get(get_doc))
        // Settings endpoints
        .route(
            "/api/v2/settings/metadata",
            get(get_settings_metadata).put(update_settings_metadata),
        )
        .route(
            "/api/v2/settings/relationship-definitions",
            get(list_relationship_defs).post(create_relationship_def),
        )
        .route(
            "/api/v2/settings/relationship-definitions/:name",
            put(update_relationship_def).delete(delete_relationship_def),
        )
        .route(
            "/api/v2/settings/type-definitions",
            get(list_type_defs).post(create_type_def),
        )
        .route(
            "/api/v2/settings/type-definitions/:name",
            put(update_type_def).delete(delete_type_def),
        )
        .route(
            "/api/v2/settings/reaction-definitions",
            get(list_reaction_defs).post(create_reaction_def),
        )
        .route(
            "/api/v2/settings/reaction-definitions/:name",
            put(update_reaction_def).delete(delete_reaction_def),
        )
        .route(
            "/api/v2/settings/id-config",
            get(get_id_config).put(update_id_config),
        )
        .route(
            "/api/v2/settings/prefixes",
            get(get_prefixes).put(update_prefixes),
        )
        // Queue endpoints (STORY-0367)
        .route("/api/v2/queue/:user_id", get(queue_list).post(queue_add))
        .route(
            "/api/v2/queue/:user_id/:req_id",
            delete(queue_remove).patch(queue_update),
        )
        .route("/api/v2/queue/:user_id/reorder", post(queue_reorder))
        // Parent assignment endpoint
        .route("/api/v2/requirements/:id/parent", put(set_parent_legacy))
        // Reload endpoint
        .route("/api/v2/reload", post(reload_legacy))
        // Analytics endpoint
        .route("/api/v2/analytics", get(get_analytics))
        // Team dashboard (read-only) — trace:STORY-648
        .route("/api/v2/team", get(get_team_legacy))
        .route("/api/v2/coordination", get(get_coordination_legacy))
        // Team dashboard write endpoints — trace:STORY-650
        .route(
            "/api/v2/requirements/:id/assignee",
            put(set_assignee_legacy),
        )
        .route("/api/v2/team/:user/role", put(set_team_role_legacy))
        // Jira sync endpoint
        .route("/api/v2/jira/sync", get(get_jira_sync))
        .with_state(state)
}

// ============================================================================
// Response types
// ============================================================================

#[derive(Serialize)]
struct ApiError {
    error: String,
    code: u16,
}

impl ApiError {
    fn new(code: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Self>) {
        (
            code,
            Json(Self {
                error: message.into(),
                code: code.as_u16(),
            }),
        )
    }
}

/// Map a server-side store save failure to a REST error: 409 when a
/// concurrent edit conflicts (the in-memory store was reloaded; retry), 500
/// otherwise.
// trace:BUG-1612 | ai:claude
fn save_api_error(e: crate::service::StoreSaveError) -> (StatusCode, Json<ApiError>) {
    ApiError::new(e.http_status(), e.message().to_string())
}

#[derive(Serialize)]
struct PingResponse {
    status: String,
    version: String,
    uptime_seconds: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectResponse {
    name: String,
    description: String,
    created_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectListResponse {
    projects: Vec<ProjectResponse>,
}

// ============================================================================
// Query parameters
// ============================================================================

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    status: Option<String>,
    priority: Option<String>,
    // URL-param canonical name stays `type` (idiomatic for query
    // strings); add `reqType` alias so the same name works in body and
    // query contexts. trace:BUG-1-050 | ai:claude
    #[serde(rename = "type", alias = "reqType")]
    req_type: Option<String>,
    feature: Option<String>,
    owner: Option<String>,
    include_archived: Option<bool>,
    limit: Option<i32>,
    offset: Option<i32>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SearchQuery {
    q: Option<String>,
    search_title: Option<bool>,
    search_description: Option<bool>,
    search_comments: Option<bool>,
    search_spec_id: Option<bool>,
    status: Option<String>,
    // URL-param canonical name stays `type` (idiomatic for query
    // strings); add `reqType` alias so the same name works in body and
    // query contexts. trace:BUG-1-050 | ai:claude
    #[serde(rename = "type", alias = "reqType")]
    req_type: Option<String>,
    feature: Option<String>,
    include_archived: Option<bool>,
    limit: Option<i32>,
}

// ============================================================================
// Request types
// ============================================================================

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateProjectRequest {
    name: String,
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRequirementRequest {
    title: String,
    description: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    owner: Option<String>,
    feature: Option<String>,
    // Accept BOTH `reqType` (matches the read-side response shape — what
    // a client naturally tries first based on GET /api/requirements
    // output) AND `type` (back-compat with prior callers that knew
    // about the rename). trace:BUG-1-050 | ai:claude
    #[serde(rename = "reqType", alias = "type")]
    req_type: Option<String>,
    tags: Option<Vec<String>>,
    prefix_override: Option<String>,
    created_by: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateRequirementRequest {
    title: Option<String>,
    description: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    owner: Option<String>,
    feature: Option<String>,
    // See CreateRequirementRequest — accept reqType OR type.
    // trace:BUG-1-050 | ai:claude
    #[serde(rename = "reqType", alias = "type")]
    req_type: Option<String>,
    tags: Option<Vec<String>>,
    replace_tags: Option<bool>,
    archived: Option<bool>,
    custom_status: Option<String>,
    custom_priority: Option<String>,
    custom_fields: Option<std::collections::HashMap<String, String>>,
    replace_custom_fields: Option<bool>,
    #[allow(dead_code)]
    // accepted from clients for audit; not yet stamped into the requirement record
    modified_by: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddCommentRequest {
    content: String,
    author: Option<String>,
    #[allow(dead_code)]
    // accepted from clients for threading; not yet wired into the comment add path
    parent_comment_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthLoginRequest {
    identifier: String,
    #[serde(default)]
    pin: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthConfigResponse {
    mode: String,
    auth_enabled: bool,
    pin_enabled: bool,
    oidc_enabled: bool,
    default_role: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthUserResponse {
    id: String,
    spec_id: Option<String>,
    name: String,
    email: String,
    handle: String,
    archived: bool,
    has_pin: bool,
    role: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthLoginResponse {
    authenticated: bool,
    mode: String,
    session_token: String,
    user: AuthUserResponse,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthMeResponse {
    mode: String,
    authenticated: bool,
    user: AuthenticatedUser,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OidcStartResponse {
    mode: String,
    authorization_url: String,
    state: String,
}

#[derive(Deserialize)]
struct OidcCallbackQuery {
    code: String,
    state: String,
}

fn find_user<'a>(users: &'a [models::User], identifier: &str) -> Option<&'a models::User> {
    users.iter().find(|u| {
        u.handle.eq_ignore_ascii_case(identifier)
            || u.email.eq_ignore_ascii_case(identifier)
            || u.name.eq_ignore_ascii_case(identifier)
            || u.spec_id
                .as_ref()
                .map(|s| s.eq_ignore_ascii_case(identifier))
                .unwrap_or(false)
    })
}

fn auth_user_to_response(user: &models::User, role: &str) -> AuthUserResponse {
    AuthUserResponse {
        id: user.id.to_string(),
        spec_id: user.spec_id.clone(),
        name: user.name.clone(),
        email: user.email.clone(),
        handle: user.handle.clone(),
        archived: user.archived,
        has_pin: user.has_pin(),
        role: role.to_string(),
    }
}

fn oidc_identifier(info: &OidcUserInfo) -> Option<String> {
    if let Some(v) = info.preferred_username.as_ref().filter(|v| !v.is_empty()) {
        return Some(v.clone());
    }
    if let Some(v) = info.email.as_ref().filter(|v| !v.is_empty()) {
        return Some(v.clone());
    }
    if let Some(v) = info.sub.as_ref().filter(|v| !v.is_empty()) {
        return Some(v.clone());
    }
    if let Some(v) = info.name.as_ref().filter(|v| !v.is_empty()) {
        return Some(v.clone());
    }
    None
}

// ============================================================================
// Helper: Extract project from headers and get backend
// ============================================================================

async fn get_project_backend(
    app_state: &AppState,
    headers: &HeaderMap,
) -> Result<Arc<ServerState>, (StatusCode, Json<ApiError>)> {
    let project = headers
        .get("x-project")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "Missing X-Project header. Specify which project to access.",
            )
        })?;

    let backend = app_state
        .project_manager
        .get_backend(project)
        .await
        .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, format!("Project error: {}", e)))?;
    backend.check_reload().await;
    Ok(backend)
}

// ============================================================================
// V2 API Handlers (direct aida_core models)
// ============================================================================

async fn auth_config(
    Extension(auth): Extension<Arc<WebAuthState>>,
) -> Result<Json<AuthConfigResponse>, (StatusCode, Json<ApiError>)> {
    Ok(Json(AuthConfigResponse {
        mode: auth.mode().as_str().to_string(),
        auth_enabled: auth.is_enabled(),
        pin_enabled: auth.mode().pin_enabled(),
        oidc_enabled: auth.oidc_enabled(),
        default_role: auth.role_for_handle("").as_str().to_string(),
    }))
}

async fn auth_login(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    headers: HeaderMap,
    Json(body): Json<AuthLoginRequest>,
) -> Result<Json<AuthLoginResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.is_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Authentication is disabled (AIDA_WEB_AUTH_MODE=none)",
        ));
    }
    if !auth.mode().pin_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "PIN login not enabled for this auth mode",
        ));
    }

    let backend = get_project_backend(&state, &headers).await?;
    let project = headers
        .get("x-project")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("default")
        .to_string();
    let store = backend.store.read().await;

    let user = find_user(&store.users, &body.identifier)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "User not found"))?;

    if user.has_pin() && !user.verify_pin(&body.pin) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "Invalid PIN"));
    }

    let role = auth.role_for_handle(&user.handle);
    let session_token = auth
        .create_session(
            user.id.to_string(),
            user.handle.clone(),
            user.name.clone(),
            project,
            role,
        )
        .await;

    Ok(Json(AuthLoginResponse {
        authenticated: true,
        mode: auth.mode().as_str().to_string(),
        session_token,
        user: auth_user_to_response(user, role.as_str()),
    }))
}

async fn auth_oidc_start(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    headers: HeaderMap,
) -> Result<Json<OidcStartResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.oidc_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "OIDC is not configured",
        ));
    }

    let project = headers
        .get("x-project")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("default")
        .to_string();

    // Validate project early to avoid generating unusable URLs.
    let _ = state
        .project_manager
        .get_backend(&project)
        .await
        .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, format!("Project error: {}", e)))?;

    let (authorization_url, state_token) = auth
        .build_oidc_authorize_url(&project)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "Failed to build OIDC URL"))?;

    Ok(Json(OidcStartResponse {
        mode: auth.mode().as_str().to_string(),
        authorization_url,
        state: state_token,
    }))
}

async fn auth_oidc_callback(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    Query(query): Query<OidcCallbackQuery>,
) -> Result<Json<AuthLoginResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.oidc_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "OIDC is not configured",
        ));
    }

    let project = auth
        .consume_oidc_state(&query.state)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "Invalid or expired OIDC state"))?;

    let backend = state
        .project_manager
        .get_backend(&project)
        .await
        .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, format!("Project error: {}", e)))?;

    let userinfo = auth
        .exchange_oidc_code(&query.code)
        .await
        .map_err(|e| match e {
            OidcError::ExchangeFailed(msg) | OidcError::UserInfoFailed(msg) => {
                ApiError::new(StatusCode::UNAUTHORIZED, msg)
            }
            _ => ApiError::new(StatusCode::UNAUTHORIZED, "OIDC authentication failed"),
        })?;

    let identifier = oidc_identifier(&userinfo).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "OIDC user payload missing identifier",
        )
    })?;
    let store = backend.store.read().await;
    let user = find_user(&store.users, &identifier).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "No matching AIDA user for OIDC identity",
        )
    })?;

    let role = auth.role_for_handle(&user.handle);
    let session_token = auth
        .create_session(
            user.id.to_string(),
            user.handle.clone(),
            user.name.clone(),
            project,
            role,
        )
        .await;

    Ok(Json(AuthLoginResponse {
        authenticated: true,
        mode: auth.mode().as_str().to_string(),
        session_token,
        user: auth_user_to_response(user, role.as_str()),
    }))
}

async fn auth_me(
    Extension(auth): Extension<Arc<WebAuthState>>,
    user: Option<Extension<AuthenticatedUser>>,
) -> Result<Json<AuthMeResponse>, (StatusCode, Json<ApiError>)> {
    let user = user
        .map(|u| u.0)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "Not authenticated"))?;
    Ok(Json(AuthMeResponse {
        mode: auth.mode().as_str().to_string(),
        authenticated: true,
        user,
    }))
}

async fn auth_logout(
    Extension(auth): Extension<Arc<WebAuthState>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if let Some(token) = extract_token(&headers) {
        auth.remove_session(&token).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

// ── Account management ──────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterRequest {
    handle: String,
    name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    pin: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPinRequest {
    #[serde(default)]
    current_pin: String,
    new_pin: String,
}

async fn auth_register(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    headers: HeaderMap,
    Json(body): Json<RegisterRequest>,
) -> Result<Json<AuthLoginResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.is_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Authentication is disabled",
        ));
    }

    let handle = body.handle.trim().to_lowercase();
    if handle.is_empty() || handle.len() > 32 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Handle must be 1-32 characters",
        ));
    }

    let backend = get_project_backend(&state, &headers).await?;
    let project = headers
        .get("x-project")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("default")
        .to_string();

    // Check handle uniqueness
    {
        let store = backend.store.read().await;
        if store
            .users
            .iter()
            .any(|u| u.handle.to_lowercase() == handle)
        {
            return Err(ApiError::new(StatusCode::CONFLICT, "Handle already taken"));
        }
    }

    let mut user = models::User::new(
        body.name.trim().to_string(),
        body.email.trim().to_string(),
        handle.clone(),
    );
    if !body.pin.is_empty() {
        user.set_pin(&body.pin);
    }

    let mut store = backend.store.write().await;
    store.add_user(user.clone());
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    backend.save_store(&mut store).map_err(save_api_error)?;

    let role = auth.role_for_handle(&user.handle);
    let session_token = auth
        .create_session(
            user.id.to_string(),
            user.handle.clone(),
            user.name.clone(),
            project,
            role,
        )
        .await;

    Ok(Json(AuthLoginResponse {
        authenticated: true,
        mode: auth.mode().as_str().to_string(),
        session_token,
        user: auth_user_to_response(&user, role.as_str()),
    }))
}

async fn auth_set_pin(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    Extension(session_user): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Json(body): Json<SetPinRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if !auth.mode().pin_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "PIN auth not enabled",
        ));
    }

    if body.new_pin.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "New PIN cannot be empty",
        ));
    }

    let backend = get_project_backend(&state, &headers).await?;
    let mut store = backend.store.write().await;

    let user = store
        .users
        .iter_mut()
        .find(|u| u.id.to_string() == session_user.user_id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "User not found"))?;

    // If user already has a PIN, verify the current one
    if user.has_pin() && !user.verify_pin(&body.current_pin) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "Current PIN is incorrect",
        ));
    }

    user.set_pin(&body.new_pin);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    backend.save_store(&mut store).map_err(save_api_error)?;

    Ok(StatusCode::NO_CONTENT)
}

// Legacy variants for single-project mode
async fn auth_register_legacy(
    State(state): State<Arc<ServerState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    Json(body): Json<RegisterRequest>,
) -> Result<Json<AuthLoginResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.is_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Authentication is disabled",
        ));
    }

    let handle = body.handle.trim().to_lowercase();
    if handle.is_empty() || handle.len() > 32 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Handle must be 1-32 characters",
        ));
    }

    state.check_reload().await;

    {
        let store = state.store.read().await;
        if store
            .users
            .iter()
            .any(|u| u.handle.to_lowercase() == handle)
        {
            return Err(ApiError::new(StatusCode::CONFLICT, "Handle already taken"));
        }
    }

    let mut user = models::User::new(
        body.name.trim().to_string(),
        body.email.trim().to_string(),
        handle.clone(),
    );
    if !body.pin.is_empty() {
        user.set_pin(&body.pin);
    }

    let mut store = state.store.write().await;
    store.add_user(user.clone());
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;

    let role = auth.role_for_handle(&user.handle);
    let session_token = auth
        .create_session(
            user.id.to_string(),
            user.handle.clone(),
            user.name.clone(),
            "default".to_string(),
            role,
        )
        .await;

    Ok(Json(AuthLoginResponse {
        authenticated: true,
        mode: auth.mode().as_str().to_string(),
        session_token,
        user: auth_user_to_response(&user, role.as_str()),
    }))
}

async fn auth_set_pin_legacy(
    State(state): State<Arc<ServerState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    Extension(session_user): Extension<AuthenticatedUser>,
    Json(body): Json<SetPinRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if !auth.mode().pin_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "PIN auth not enabled",
        ));
    }
    if body.new_pin.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "New PIN cannot be empty",
        ));
    }

    state.check_reload().await;
    let mut store = state.store.write().await;

    let user = store
        .users
        .iter_mut()
        .find(|u| u.id.to_string() == session_user.user_id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "User not found"))?;

    if user.has_pin() && !user.verify_pin(&body.current_pin) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "Current PIN is incorrect",
        ));
    }

    user.set_pin(&body.new_pin);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;

    Ok(StatusCode::NO_CONTENT)
}

async fn list_users(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<models::User>>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;

    Ok(Json(store.users.clone()))
}

/// Query for `GET /api/v2/requirements`. `view=summary` returns the lightweight
/// [`models::RequirementSummaryDto`] projection (no comments/history/processing
/// records / long description) so the web list / board / dashboard views stop
/// downloading the ~6.5MB full graph on every render. Any other value (or
/// absence) returns the full `Requirement[]` as before. trace:BUG-571 | ai:claude
#[derive(Deserialize, Default)]
struct RequirementsListQuery {
    #[serde(default)]
    view: Option<String>,
}

fn requirements_v2_response(
    requirements: &[models::Requirement],
    query: &RequirementsListQuery,
) -> serde_json::Value {
    if query.view.as_deref() == Some("summary") {
        let summaries: Vec<models::RequirementSummaryDto> = requirements
            .iter()
            .map(models::RequirementSummaryDto::from)
            .collect();
        serde_json::json!(summaries)
    } else {
        serde_json::json!(requirements)
    }
}

async fn list_requirements_v2(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<RequirementsListQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;

    Ok(Json(requirements_v2_response(&store.requirements, &query)))
}

// ============================================================================
// Team dashboard: /api/v2/team + /api/v2/coordination (STORY-648, slice A).
//
// Both are read-only views over the shared `aida-store` substrate (the node +
// role rosters and the cross-clone coordination claims). The read + parsing
// logic lives in aida-core (`aida_core::team`) so the CLI and the server share
// one source of truth (avoids the STORY-82 drift hazard). Absent files yield
// empty arrays — never a 500. trace:STORY-648 | ai:claude
// ============================================================================

/// `{ members: [...] }` — the team roster for the dashboard.
#[derive(Serialize)]
struct TeamResponse {
    members: Vec<aida_core::team::TeamMemberDto>,
}

/// `{ claims: [...] }` — the active cross-clone coordination claims.
#[derive(Serialize)]
struct CoordinationResponse {
    claims: Vec<aida_core::team::CoordinationClaimDto>,
}

async fn get_team(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<TeamResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store_root = project_root(&backend);
    Ok(Json(TeamResponse {
        members: aida_core::team::build_team_members(&store_root),
    }))
}

async fn get_coordination(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<CoordinationResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store_root = project_root(&backend);
    Ok(Json(CoordinationResponse {
        claims: aida_core::team::list_coordination_claims(&store_root),
    }))
}

async fn get_team_legacy(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<TeamResponse>, (StatusCode, Json<ApiError>)> {
    let store_root = project_root(&state);
    Ok(Json(TeamResponse {
        members: aida_core::team::build_team_members(&store_root),
    }))
}

async fn get_coordination_legacy(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<CoordinationResponse>, (StatusCode, Json<ApiError>)> {
    let store_root = project_root(&state);
    Ok(Json(CoordinationResponse {
        claims: aida_core::team::list_coordination_claims(&store_root),
    }))
}

// ============================================================================
// Team dashboard write endpoints (STORY-650, slice C1 of EPIC-47).
//
// Two write endpoints that let the web Team page ACT, each mirroring the
// matching CLI op by reusing the shared aida-core mechanics (no duplication):
//   PUT /api/v2/requirements/:id/assignee  ≈  aida assign <id> --to <user>
//   PUT /api/v2/team/:user/role            ≈  aida team set-role <user> --role
// Both respect the existing auth/CORS/X-Project middleware (they ride the same
// routers as the other v2 PUTs). trace:STORY-650 | ai:claude
// ============================================================================

/// Body for `PUT /api/v2/requirements/:id/assignee`. `assignee: null` (or
/// omitted) unassigns. trace:STORY-650 | ai:claude
#[derive(Deserialize)]
struct SetAssigneeRequest {
    #[serde(default)]
    assignee: Option<String>,
}

/// Body for `PUT /api/v2/team/:user/role`. trace:STORY-650 | ai:claude
#[derive(Deserialize)]
struct SetRoleRequest {
    role: String,
}

/// `{ requirement, caveat? }` for the role write — `caveat` carries the
/// guardrail-not-security framing so the UI can show it. trace:STORY-650
#[derive(Serialize)]
struct SetRoleResponse {
    user: String,
    role: String,
    caveat: String,
}

/// Mirror `aida assign`: set the durable assignee on a spec, route it into that
/// user's queue, AND send the assignment mailbox notification — all reusing the
/// shared aida-core mechanics. `assignee: null` clears the assignee (the
/// unassign equivalent), which does NOT remove the spec from the former
/// assignee's queue (matching the CLI default). Returns the updated
/// requirement. trace:STORY-650 | ai:claude
async fn set_assignee_impl(
    state: Arc<ServerState>,
    id: String,
    body: SetAssigneeRequest,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;

    let target = body
        .assignee
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut store = state.store.write().await;
    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {id}"),
        )
    })?;

    let req_uuid = store.requirements[idx].id;
    let display_id = store.requirements[idx]
        .spec_id
        .clone()
        .unwrap_or_else(|| id.clone());
    let title = store.requirements[idx].title.clone();
    let previous = store.requirements[idx].assignee.clone();

    let new_assignee = target.map(str::to_string);
    let changed = store.requirements[idx].assignee != new_assignee;
    if changed {
        store.requirements[idx].assignee = new_assignee.clone();
        store.requirements[idx].modified_at = chrono::Utc::now();
    }

    let updated = store.requirements[idx].clone();

    if changed {
        // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
        state.save_store(&mut store).map_err(save_api_error)?;
    }
    drop(store);
    if changed {
        state.mark_saved().await;
    }

    // Assigning to a user: route the spec into that user's queue (idempotent —
    // skip if already there) and notify them via the mailbox. Mirrors
    // `handle_assign_command`. trace:STORY-650 | ai:claude
    if let Some(target_user) = target {
        let already_queued = state
            .backend
            .queue_list(target_user, false)
            .unwrap_or_default()
            .iter()
            .any(|e| e.requirement_id == req_uuid);
        if !already_queued {
            let entry = QueueEntry {
                user_id: target_user.to_string(),
                requirement_id: req_uuid,
                position: i64::MAX, // sentinel: queue_add auto-assigns max+1000
                added_by: "web".to_string(),
                note: None,
                added_at: chrono::Utc::now(),
                for_role: None,
                for_scope: None,
                for_session: None,
                added_by_machine: None,
                advisor_scope_stamp: None,
            };
            if let Err(e) = state.backend.queue_add(entry) {
                tracing::warn!(
                    "assigned {display_id} but could not add it to {target_user}'s queue: {e}"
                );
            }
        }

        // Notify the assignee via the mailbox (best-effort). Skip a no-op
        // re-assign that changed nothing. trace:STORY-650 | ai:claude
        if changed {
            send_assignment_notification(&state, target_user, &display_id, &title);
        }
    } else if changed {
        // Unassign: leave the spec in the former assignee's queue (the queue is
        // the now-doing list, not the assignment of record) — matches the CLI
        // `aida unassign` default. `previous` is informational only.
        let _ = previous;
    }

    Ok(Json(updated))
}

/// Write an assignment FYI to the assignee's local mailbox, reusing the shared
/// aida-core writer (the same layer `aida assign` writes). The mailbox project
/// root is the parent of the store worktree (mirroring the CLI's
/// `store_path.parent()`), falling back to the store root itself.
/// trace:STORY-650 | ai:claude
fn send_assignment_notification(
    state: &ServerState,
    recipient: &str,
    display_id: &str,
    title: &str,
) {
    use aida_core::mailbox::{Intent, Message, Recipient};
    let store_root = project_root(state);
    let project_dir = store_root.parent().unwrap_or(&store_root);
    let id = uuid::Uuid::new_v4().to_string();
    let msg = Message {
        id: id.clone(),
        thread_id: id,
        from: "web".to_string(),
        to: Recipient::Agent(recipient.to_string()),
        timestamp: chrono::Utc::now().timestamp_millis(),
        in_reply_to: None,
        body: format!("You were assigned {display_id}: {title}"),
        subject: None,
        urgent: false,
        intent: Intent::Fyi,
        retracted: false,
        deleted: false,
        archived: false,
        // Fixed system identity ("web"), not an ambiguous env fallback.
        // trace:BUG-1533 | ai:claude
        from_source: aida_core::mailbox::SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        from_session: None,
        from_vendor: None,
        relayed_from: None,
    };
    if let Err(e) = aida_core::mailbox::write_local_message(project_dir, &msg) {
        tracing::warn!("could not send mailbox notice to {recipient}: {e}");
    }
}

async fn set_assignee(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SetAssigneeRequest>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    set_assignee_impl(backend, id, body).await
}

async fn set_assignee_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<SetAssigneeRequest>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    set_assignee_impl(state, id, body).await
}

/// Mirror `aida team set-role`: validate the role, write the per-user role to
/// `registry/team.toml` (CAS push), and return the guardrail-not-security
/// caveat so the UI can surface it. trace:STORY-650 | ai:claude
async fn set_team_role_impl(
    state: Arc<ServerState>,
    user: String,
    body: SetRoleRequest,
) -> Result<Json<SetRoleResponse>, (StatusCode, Json<ApiError>)> {
    let _ = (state, user, body);
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "team seat changes require a human at an interactive TTY; use `aida team set-role` or `aida team allow-seat`",
    ))
}

async fn set_team_role(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(user): Path<String>,
    Json(body): Json<SetRoleRequest>,
) -> Result<Json<SetRoleResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    set_team_role_impl(backend, user, body).await
}

async fn set_team_role_legacy(
    State(state): State<Arc<ServerState>>,
    Path(user): Path<String>,
    Json(body): Json<SetRoleRequest>,
) -> Result<Json<SetRoleResponse>, (StatusCode, Json<ApiError>)> {
    set_team_role_impl(state, user, body).await
}

async fn auth_config_legacy(
    Extension(auth): Extension<Arc<WebAuthState>>,
) -> Result<Json<AuthConfigResponse>, (StatusCode, Json<ApiError>)> {
    Ok(Json(AuthConfigResponse {
        mode: auth.mode().as_str().to_string(),
        auth_enabled: auth.is_enabled(),
        pin_enabled: auth.mode().pin_enabled(),
        oidc_enabled: auth.oidc_enabled(),
        default_role: auth.role_for_handle("").as_str().to_string(),
    }))
}

async fn auth_login_legacy(
    State(state): State<Arc<ServerState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    Json(body): Json<AuthLoginRequest>,
) -> Result<Json<AuthLoginResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.is_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Authentication is disabled (AIDA_WEB_AUTH_MODE=none)",
        ));
    }
    if !auth.mode().pin_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "PIN login not enabled for this auth mode",
        ));
    }

    state.check_reload().await;
    let store = state.store.read().await;

    let user = find_user(&store.users, &body.identifier)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "User not found"))?;

    if user.has_pin() && !user.verify_pin(&body.pin) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "Invalid PIN"));
    }

    let role = auth.role_for_handle(&user.handle);
    let session_token = auth
        .create_session(
            user.id.to_string(),
            user.handle.clone(),
            user.name.clone(),
            "default".to_string(),
            role,
        )
        .await;

    Ok(Json(AuthLoginResponse {
        authenticated: true,
        mode: auth.mode().as_str().to_string(),
        session_token,
        user: auth_user_to_response(user, role.as_str()),
    }))
}

async fn auth_oidc_start_legacy(
    Extension(auth): Extension<Arc<WebAuthState>>,
) -> Result<Json<OidcStartResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.oidc_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "OIDC is not configured",
        ));
    }

    let (authorization_url, state_token) = auth
        .build_oidc_authorize_url("default")
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "Failed to build OIDC URL"))?;

    Ok(Json(OidcStartResponse {
        mode: auth.mode().as_str().to_string(),
        authorization_url,
        state: state_token,
    }))
}

async fn auth_oidc_callback_legacy(
    State(state): State<Arc<ServerState>>,
    Extension(auth): Extension<Arc<WebAuthState>>,
    Query(query): Query<OidcCallbackQuery>,
) -> Result<Json<AuthLoginResponse>, (StatusCode, Json<ApiError>)> {
    if !auth.oidc_enabled() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "OIDC is not configured",
        ));
    }

    let _project = auth
        .consume_oidc_state(&query.state)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "Invalid or expired OIDC state"))?;

    let userinfo = auth
        .exchange_oidc_code(&query.code)
        .await
        .map_err(|e| match e {
            OidcError::ExchangeFailed(msg) | OidcError::UserInfoFailed(msg) => {
                ApiError::new(StatusCode::UNAUTHORIZED, msg)
            }
            _ => ApiError::new(StatusCode::UNAUTHORIZED, "OIDC authentication failed"),
        })?;
    let identifier = oidc_identifier(&userinfo).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "OIDC user payload missing identifier",
        )
    })?;

    state.check_reload().await;
    let store = state.store.read().await;
    let user = find_user(&store.users, &identifier).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "No matching AIDA user for OIDC identity",
        )
    })?;

    let role = auth.role_for_handle(&user.handle);
    let session_token = auth
        .create_session(
            user.id.to_string(),
            user.handle.clone(),
            user.name.clone(),
            "default".to_string(),
            role,
        )
        .await;

    Ok(Json(AuthLoginResponse {
        authenticated: true,
        mode: auth.mode().as_str().to_string(),
        session_token,
        user: auth_user_to_response(user, role.as_str()),
    }))
}

// ============================================================================
// Project management handlers
// ============================================================================

async fn list_projects(
    State(state): State<Arc<AppState>>,
) -> Result<Json<ProjectListResponse>, (StatusCode, Json<ApiError>)> {
    let projects = state.project_manager.list_projects().await;
    Ok(Json(ProjectListResponse {
        projects: projects
            .into_iter()
            .map(|p| ProjectResponse {
                name: p.name,
                description: p.description,
                created_at: p.created_at.to_rfc3339(),
            })
            .collect(),
    }))
}

async fn create_project(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectResponse>), (StatusCode, Json<ApiError>)> {
    let project = state
        .project_manager
        .create_project(&body.name, &body.description.unwrap_or_default())
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;

    Ok((
        StatusCode::CREATED,
        Json(ProjectResponse {
            name: project.name,
            description: project.description,
            created_at: project.created_at.to_rfc3339(),
        }),
    ))
}

async fn get_project(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<ProjectResponse>, (StatusCode, Json<ApiError>)> {
    let project = state
        .project_manager
        .get_project(&name)
        .await
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Project not found: {}", name),
            )
        })?;

    Ok(Json(ProjectResponse {
        name: project.name,
        description: project.description,
        created_at: project.created_at.to_rfc3339(),
    }))
}

async fn delete_project(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    state
        .project_manager
        .delete_project(&name)
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;

    Ok(Json(serde_json::json!({
        "success": true,
        "message": format!("Project '{}' deleted", name)
    })))
}

// ============================================================================
// Server status handlers
// ============================================================================

async fn ping(State(_state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(PingResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_seconds: 0, // TODO: Track server start time
    })
}

async fn get_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<proto::GetServerStatusResponse>, (StatusCode, Json<ApiError>)> {
    // If X-Project header is provided, get status for that project
    if let Some(project_header) = headers.get("x-project") {
        if let Ok(project) = project_header.to_str() {
            if let Ok(backend) = state.project_manager.get_backend(project).await {
                let backend_type = backend.backend.backend_type();
                return Ok(Json(proto::GetServerStatusResponse {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    status: "running".to_string(),
                    uptime_seconds: backend.start_time.elapsed().as_secs() as i64,
                    active_connections: 0,
                    storage_backend: backend_type.to_string().to_lowercase(),
                    storage_path: project.to_string(),
                }));
            }
        }
    }

    // Generic status without project context
    Ok(Json(proto::GetServerStatusResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        status: "running".to_string(),
        uptime_seconds: 0,
        active_connections: 0,
        storage_backend: "multi-project".to_string(),
        storage_path: state
            .project_manager
            .data_dir()
            .to_string_lossy()
            .to_string(),
    }))
}

// ============================================================================
// Store handlers (require X-Project header)
// ============================================================================

async fn get_store(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<proto::GetStoreResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;
    Ok(Json(proto::GetStoreResponse {
        store: Some(store_to_proto(&store)),
    }))
}

async fn get_store_metadata(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<proto::GetStoreMetadataResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;
    Ok(Json(proto::GetStoreMetadataResponse {
        name: store.name.clone(),
        title: store.title.clone(),
        description: store.description.clone(),
        requirement_count: store.requirements.len() as i32,
        user_count: store.users.len() as i32,
        feature_count: store.features.len() as i32,
    }))
}

// ============================================================================
// Requirements handlers (require X-Project header)
// ============================================================================

async fn list_requirements(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<proto::ListRequirementsResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;

    let mut requirements: Vec<_> = store
        .requirements
        .iter()
        .filter(|req| {
            if !query.include_archived.unwrap_or(false) && req.archived {
                return false;
            }
            if let Some(ref status) = query.status {
                if format!("{:?}", req.status).to_lowercase() != status.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref priority) = query.priority {
                if format!("{:?}", req.priority).to_lowercase() != priority.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref req_type) = query.req_type {
                if format!("{:?}", req.req_type).to_lowercase() != req_type.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref feature) = query.feature {
                if req.feature.to_lowercase() != feature.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref owner) = query.owner {
                if req.owner.to_lowercase() != owner.to_lowercase() {
                    return false;
                }
            }
            true
        })
        .map(requirement_to_proto)
        .collect();

    let total_count = requirements.len() as i32;

    let offset = query.offset.unwrap_or(0) as usize;
    let limit = query.limit.unwrap_or(0) as usize;

    if offset > 0 {
        requirements = requirements.into_iter().skip(offset).collect();
    }
    if limit > 0 {
        requirements = requirements.into_iter().take(limit).collect();
    }

    Ok(Json(proto::ListRequirementsResponse {
        requirements,
        total_count,
    }))
}

async fn get_requirement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<proto::GetRequirementResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;

    let req = find_requirement(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    Ok(Json(proto::GetRequirementResponse {
        requirement: Some(requirement_to_proto(req)),
    }))
}

async fn create_requirement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<CreateRequirementRequest>,
) -> Result<(StatusCode, Json<proto::CreateRequirementResponse>), (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let mut store = backend.store.write().await;

    let mut new_req = aida_core::Requirement::new(body.title, body.description.unwrap_or_default());
    new_req.status = parse_status(&body.status.unwrap_or_else(|| "Draft".to_string()));
    new_req.priority = parse_priority(&body.priority.unwrap_or_else(|| "Medium".to_string()));
    new_req.req_type = parse_req_type(&body.req_type.unwrap_or_else(|| "Functional".to_string()));
    new_req.owner = body.owner.unwrap_or_default();
    new_req.feature = body.feature.unwrap_or_else(|| "Uncategorized".to_string());
    new_req.prefix_override = body.prefix_override;
    new_req.created_by = body.created_by;
    if let Some(tags) = body.tags {
        new_req.tags = tags.into_iter().collect();
    }

    let feature_prefix = store
        .features
        .iter()
        .find(|f| f.name == new_req.feature)
        .map(|f| f.prefix.clone());
    let type_prefix = store
        .type_definitions
        .iter()
        .find(|td| {
            td.name
                == new_req
                    .req_type
                    .to_string()
                    .replace(" ", "")
                    .replace("-", "")
        })
        .and_then(|td| td.prefix.clone());

    store.add_requirement_with_id(
        new_req.clone(),
        feature_prefix.as_deref(),
        type_prefix.as_deref(),
    );

    let added_req = store.requirements.last().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to add requirement",
        )
    })?;
    let spec_id = added_req.spec_id.clone().unwrap_or_default();
    let proto_req = requirement_to_proto(added_req);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    backend.save_current().await.map_err(save_api_error)?;

    Ok((
        StatusCode::CREATED,
        Json(proto::CreateRequirementResponse {
            requirement: Some(proto_req),
            spec_id,
        }),
    ))
}

async fn update_requirement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<UpdateRequirementRequest>,
) -> Result<Json<proto::UpdateRequirementResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let mut store = backend.store.write().await;

    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    let req = &mut store.requirements[idx];

    if let Some(title) = body.title {
        req.title = title;
    }
    if let Some(description) = body.description {
        req.description = description;
    }
    if let Some(status) = body.status {
        // BUG-1637: through the one shared status-history helper.
        // trace:BUG-1637 | ai:claude
        aida_core::conflict::set_status_recorded(req, parse_status(&status), REST_STATUS_AUTHOR);
    }
    if let Some(priority) = body.priority {
        req.priority = parse_priority(&priority);
    }
    if let Some(owner) = body.owner {
        req.owner = owner;
    }
    if let Some(feature) = body.feature {
        req.feature = feature;
    }
    if let Some(req_type) = body.req_type {
        req.req_type = parse_req_type(&req_type);
    }
    if let Some(archived) = body.archived {
        req.archived = archived;
    }
    if let Some(custom_status) = body.custom_status {
        req.custom_status = Some(custom_status);
    }
    if let Some(custom_priority) = body.custom_priority {
        req.custom_priority = Some(custom_priority);
    }
    if let Some(tags) = body.tags {
        if body.replace_tags.unwrap_or(false) {
            req.tags = tags.into_iter().collect();
        } else {
            req.tags.extend(tags);
        }
    }
    if let Some(custom_fields) = body.custom_fields {
        if body.replace_custom_fields.unwrap_or(false) {
            req.custom_fields = custom_fields;
        } else {
            req.custom_fields.extend(custom_fields);
        }
    }

    req.modified_at = chrono::Utc::now();

    let proto_req = requirement_to_proto(req);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    backend.save_current().await.map_err(save_api_error)?;

    Ok(Json(proto::UpdateRequirementResponse {
        requirement: Some(proto_req),
    }))
}

async fn delete_requirement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<proto::DeleteRequirementResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let mut store = backend.store.write().await;

    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    store.requirements.remove(idx);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    backend.save_current().await.map_err(save_api_error)?;

    Ok(Json(proto::DeleteRequirementResponse {
        success: true,
        message: format!("Deleted requirement: {}", id),
    }))
}

async fn add_comment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AddCommentRequest>,
) -> Result<(StatusCode, Json<proto::AddCommentResponse>), (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let mut store = backend.store.write().await;

    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    // trace:BUG-1614 | ai:claude — Comment::new takes (author, content); do not swap.
    let comment = aida_core::Comment::new(
        body.author.unwrap_or_else(|| "anonymous".to_string()),
        body.content,
    );

    let proto_comment = comment_to_proto(&comment);
    store.requirements[idx].comments.push(comment);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    backend.save_current().await.map_err(save_api_error)?;

    Ok((
        StatusCode::CREATED,
        Json(proto::AddCommentResponse {
            comment: Some(proto_comment),
        }),
    ))
}

async fn search_requirements(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> Result<Json<proto::SearchRequirementsResponse>, (StatusCode, Json<ApiError>)> {
    let backend = get_project_backend(&state, &headers).await?;
    let store = backend.store.read().await;
    let search_text = query.q.unwrap_or_default().to_lowercase();

    let search_title = query.search_title.unwrap_or(true);
    let search_description = query.search_description.unwrap_or(true);
    let search_comments = query.search_comments.unwrap_or(false);
    let search_spec_id = query.search_spec_id.unwrap_or(true);

    let mut results: Vec<_> = store
        .requirements
        .iter()
        .filter(|req| {
            if !query.include_archived.unwrap_or(false) && req.archived {
                return false;
            }
            if let Some(ref status) = query.status {
                if format!("{:?}", req.status).to_lowercase() != status.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref req_type) = query.req_type {
                if format!("{:?}", req.req_type).to_lowercase() != req_type.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref feature) = query.feature {
                if req.feature.to_lowercase() != feature.to_lowercase() {
                    return false;
                }
            }

            if search_text.is_empty() {
                return true;
            }
            let mut matched = false;
            if search_title && req.title.to_lowercase().contains(&search_text) {
                matched = true;
            }
            if search_description && req.description.to_lowercase().contains(&search_text) {
                matched = true;
            }
            if search_spec_id {
                if let Some(ref spec_id) = req.spec_id {
                    if spec_id.to_lowercase().contains(&search_text) {
                        matched = true;
                    }
                }
            }
            if search_comments {
                for comment in &req.comments {
                    if comment.content.to_lowercase().contains(&search_text) {
                        matched = true;
                        break;
                    }
                }
            }
            matched
        })
        .map(requirement_to_proto)
        .collect();

    let total_matches = results.len() as i32;

    if let Some(limit) = query.limit {
        if limit > 0 {
            results = results.into_iter().take(limit as usize).collect();
        }
    }

    Ok(Json(proto::SearchRequirementsResponse {
        requirements: results,
        total_matches,
    }))
}

// ============================================================================
// Legacy handlers (for backwards compatibility with single-project mode)
// ============================================================================

async fn ping_legacy(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    Json(PingResponse {
        status: "ok".to_string(),
        version: state.version.clone(),
        uptime_seconds: state.start_time.elapsed().as_secs(),
    })
}

async fn get_status_legacy(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<proto::GetServerStatusResponse>, (StatusCode, Json<ApiError>)> {
    let _store = state.store.read().await;
    let backend_type = state.backend.backend_type();

    Ok(Json(proto::GetServerStatusResponse {
        version: state.version.clone(),
        status: "running".to_string(),
        uptime_seconds: state.start_time.elapsed().as_secs() as i64,
        active_connections: 0,
        storage_backend: backend_type.to_string().to_lowercase(),
        storage_path: format!("{}", backend_type),
    }))
}

async fn get_store_legacy(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<proto::GetStoreResponse>, (StatusCode, Json<ApiError>)> {
    let store = state.store.read().await;
    Ok(Json(proto::GetStoreResponse {
        store: Some(store_to_proto(&store)),
    }))
}

async fn get_store_metadata_legacy(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<proto::GetStoreMetadataResponse>, (StatusCode, Json<ApiError>)> {
    let store = state.store.read().await;
    Ok(Json(proto::GetStoreMetadataResponse {
        name: store.name.clone(),
        title: store.title.clone(),
        description: store.description.clone(),
        requirement_count: store.requirements.len() as i32,
        user_count: store.users.len() as i32,
        feature_count: store.features.len() as i32,
    }))
}

async fn list_requirements_legacy(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListQuery>,
) -> Result<Json<proto::ListRequirementsResponse>, (StatusCode, Json<ApiError>)> {
    let store = state.store.read().await;

    let mut requirements: Vec<_> = store
        .requirements
        .iter()
        .filter(|req| {
            if !query.include_archived.unwrap_or(false) && req.archived {
                return false;
            }
            if let Some(ref status) = query.status {
                if format!("{:?}", req.status).to_lowercase() != status.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref priority) = query.priority {
                if format!("{:?}", req.priority).to_lowercase() != priority.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref req_type) = query.req_type {
                if format!("{:?}", req.req_type).to_lowercase() != req_type.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref feature) = query.feature {
                if req.feature.to_lowercase() != feature.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref owner) = query.owner {
                if req.owner.to_lowercase() != owner.to_lowercase() {
                    return false;
                }
            }
            true
        })
        .map(requirement_to_proto)
        .collect();

    let total_count = requirements.len() as i32;

    let offset = query.offset.unwrap_or(0) as usize;
    let limit = query.limit.unwrap_or(0) as usize;

    if offset > 0 {
        requirements = requirements.into_iter().skip(offset).collect();
    }
    if limit > 0 {
        requirements = requirements.into_iter().take(limit).collect();
    }

    Ok(Json(proto::ListRequirementsResponse {
        requirements,
        total_count,
    }))
}

async fn get_requirement_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<proto::GetRequirementResponse>, (StatusCode, Json<ApiError>)> {
    let store = state.store.read().await;

    let req = find_requirement(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    Ok(Json(proto::GetRequirementResponse {
        requirement: Some(requirement_to_proto(req)),
    }))
}

async fn create_requirement_legacy(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<CreateRequirementRequest>,
) -> Result<(StatusCode, Json<proto::CreateRequirementResponse>), (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;

    let mut new_req = aida_core::Requirement::new(body.title, body.description.unwrap_or_default());
    new_req.status = parse_status(&body.status.unwrap_or_else(|| "Draft".to_string()));
    new_req.priority = parse_priority(&body.priority.unwrap_or_else(|| "Medium".to_string()));
    new_req.req_type = parse_req_type(&body.req_type.unwrap_or_else(|| "Functional".to_string()));
    new_req.owner = body.owner.unwrap_or_default();
    new_req.feature = body.feature.unwrap_or_else(|| "Uncategorized".to_string());
    new_req.prefix_override = body.prefix_override;
    new_req.created_by = body.created_by;
    if let Some(tags) = body.tags {
        new_req.tags = tags.into_iter().collect();
    }

    let feature_prefix = store
        .features
        .iter()
        .find(|f| f.name == new_req.feature)
        .map(|f| f.prefix.clone());
    let type_prefix = store
        .type_definitions
        .iter()
        .find(|td| {
            td.name
                == new_req
                    .req_type
                    .to_string()
                    .replace(" ", "")
                    .replace("-", "")
        })
        .and_then(|td| td.prefix.clone());

    store.add_requirement_with_id(
        new_req.clone(),
        feature_prefix.as_deref(),
        type_prefix.as_deref(),
    );

    let added_req = store.requirements.last().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to add requirement",
        )
    })?;
    let spec_id = added_req.spec_id.clone().unwrap_or_default();
    let proto_req = requirement_to_proto(added_req);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    state.save_current().await.map_err(save_api_error)?;

    Ok((
        StatusCode::CREATED,
        Json(proto::CreateRequirementResponse {
            requirement: Some(proto_req),
            spec_id,
        }),
    ))
}

async fn update_requirement_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateRequirementRequest>,
) -> Result<Json<proto::UpdateRequirementResponse>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;

    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    let req = &mut store.requirements[idx];

    if let Some(title) = body.title {
        req.title = title;
    }
    if let Some(description) = body.description {
        req.description = description;
    }
    if let Some(status) = body.status {
        // BUG-1637: through the one shared status-history helper.
        // trace:BUG-1637 | ai:claude
        aida_core::conflict::set_status_recorded(req, parse_status(&status), REST_STATUS_AUTHOR);
    }
    if let Some(priority) = body.priority {
        req.priority = parse_priority(&priority);
    }
    if let Some(owner) = body.owner {
        req.owner = owner;
    }
    if let Some(feature) = body.feature {
        req.feature = feature;
    }
    if let Some(req_type) = body.req_type {
        req.req_type = parse_req_type(&req_type);
    }
    if let Some(archived) = body.archived {
        req.archived = archived;
    }
    if let Some(custom_status) = body.custom_status {
        req.custom_status = Some(custom_status);
    }
    if let Some(custom_priority) = body.custom_priority {
        req.custom_priority = Some(custom_priority);
    }
    if let Some(tags) = body.tags {
        if body.replace_tags.unwrap_or(false) {
            req.tags = tags.into_iter().collect();
        } else {
            req.tags.extend(tags);
        }
    }
    if let Some(custom_fields) = body.custom_fields {
        if body.replace_custom_fields.unwrap_or(false) {
            req.custom_fields = custom_fields;
        } else {
            req.custom_fields.extend(custom_fields);
        }
    }

    req.modified_at = chrono::Utc::now();

    let proto_req = requirement_to_proto(req);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    state.save_current().await.map_err(save_api_error)?;

    Ok(Json(proto::UpdateRequirementResponse {
        requirement: Some(proto_req),
    }))
}

async fn delete_requirement_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<proto::DeleteRequirementResponse>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;

    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    store.requirements.remove(idx);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    state.save_current().await.map_err(save_api_error)?;

    Ok(Json(proto::DeleteRequirementResponse {
        success: true,
        message: format!("Deleted requirement: {}", id),
    }))
}

async fn add_comment_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<AddCommentRequest>,
) -> Result<(StatusCode, Json<proto::AddCommentResponse>), (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;

    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", id),
        )
    })?;

    // trace:BUG-1614 | ai:claude — Comment::new takes (author, content); do not swap.
    let comment = aida_core::Comment::new(
        body.author.unwrap_or_else(|| "anonymous".to_string()),
        body.content,
    );

    let proto_comment = comment_to_proto(&comment);
    store.requirements[idx].comments.push(comment);

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    state.save_current().await.map_err(save_api_error)?;

    Ok((
        StatusCode::CREATED,
        Json(proto::AddCommentResponse {
            comment: Some(proto_comment),
        }),
    ))
}

async fn search_requirements_legacy(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<proto::SearchRequirementsResponse>, (StatusCode, Json<ApiError>)> {
    let store = state.store.read().await;
    let search_text = query.q.unwrap_or_default().to_lowercase();

    let search_title = query.search_title.unwrap_or(true);
    let search_description = query.search_description.unwrap_or(true);
    let search_comments = query.search_comments.unwrap_or(false);
    let search_spec_id = query.search_spec_id.unwrap_or(true);

    let mut results: Vec<_> = store
        .requirements
        .iter()
        .filter(|req| {
            if !query.include_archived.unwrap_or(false) && req.archived {
                return false;
            }
            if let Some(ref status) = query.status {
                if format!("{:?}", req.status).to_lowercase() != status.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref req_type) = query.req_type {
                if format!("{:?}", req.req_type).to_lowercase() != req_type.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref feature) = query.feature {
                if req.feature.to_lowercase() != feature.to_lowercase() {
                    return false;
                }
            }

            if search_text.is_empty() {
                return true;
            }
            let mut matched = false;
            if search_title && req.title.to_lowercase().contains(&search_text) {
                matched = true;
            }
            if search_description && req.description.to_lowercase().contains(&search_text) {
                matched = true;
            }
            if search_spec_id {
                if let Some(ref spec_id) = req.spec_id {
                    if spec_id.to_lowercase().contains(&search_text) {
                        matched = true;
                    }
                }
            }
            if search_comments {
                for comment in &req.comments {
                    if comment.content.to_lowercase().contains(&search_text) {
                        matched = true;
                        break;
                    }
                }
            }
            matched
        })
        .map(requirement_to_proto)
        .collect();

    let total_matches = results.len() as i32;

    if let Some(limit) = query.limit {
        if limit > 0 {
            results = results.into_iter().take(limit as usize).collect();
        }
    }

    Ok(Json(proto::SearchRequirementsResponse {
        requirements: results,
        total_matches,
    }))
}

// ============================================================================
// Helper functions
// ============================================================================

fn find_requirement<'a>(
    store: &'a aida_core::RequirementsStore,
    id: &str,
) -> Option<&'a aida_core::Requirement> {
    if let Ok(uuid) = uuid::Uuid::parse_str(id) {
        return store.requirements.iter().find(|r| r.id == uuid);
    }
    store
        .requirements
        .iter()
        .find(|r| r.spec_id.as_ref().map(|s| s == id).unwrap_or(false))
}

fn find_requirement_index(store: &aida_core::RequirementsStore, id: &str) -> Option<usize> {
    if let Ok(uuid) = uuid::Uuid::parse_str(id) {
        return store.requirements.iter().position(|r| r.id == uuid);
    }
    store
        .requirements
        .iter()
        .position(|r| r.spec_id.as_ref().map(|s| s == id).unwrap_or(false))
}

/// BUG-1637: history author for a status change made through the REST API,
/// which carries no caller identity. It is not an automated author, so the
/// BUG-1625 merge guard treats the change as intentional.
// trace:BUG-1637 | ai:claude
pub(crate) const REST_STATUS_AUTHOR: &str = "aida-rest";

fn parse_status(s: &str) -> aida_core::RequirementStatus {
    match s.to_lowercase().as_str() {
        "draft" => aida_core::RequirementStatus::Draft,
        "approved" => aida_core::RequirementStatus::Approved,
        "planned" => aida_core::RequirementStatus::Planned,
        "inprogress" | "in_progress" | "in-progress" => aida_core::RequirementStatus::InProgress,
        "done" => aida_core::RequirementStatus::Done,
        "completed" => aida_core::RequirementStatus::Completed,
        "rejected" => aida_core::RequirementStatus::Rejected,
        // trace:TASK-1176 | ai:claude
        "superseded" => aida_core::RequirementStatus::Superseded,
        "needsattention" | "needs_attention" | "needs-attention" => {
            aida_core::RequirementStatus::NeedsAttention
        }
        _ => aida_core::RequirementStatus::Draft,
    }
}

fn parse_priority(s: &str) -> aida_core::RequirementPriority {
    match s.to_lowercase().as_str() {
        "high" => aida_core::RequirementPriority::High,
        "medium" => aida_core::RequirementPriority::Medium,
        "low" => aida_core::RequirementPriority::Low,
        _ => aida_core::RequirementPriority::Medium,
    }
}

fn parse_req_type(s: &str) -> aida_core::RequirementType {
    match s.to_lowercase().as_str() {
        "functional" => aida_core::RequirementType::Functional,
        "nonfunctional" | "non_functional" | "non-functional" => {
            aida_core::RequirementType::NonFunctional
        }
        "system" => aida_core::RequirementType::System,
        "user" => aida_core::RequirementType::User,
        "changerequest" | "change_request" | "change-request" => {
            aida_core::RequirementType::ChangeRequest
        }
        "bug" => aida_core::RequirementType::Bug,
        "epic" => aida_core::RequirementType::Epic,
        "story" => aida_core::RequirementType::Story,
        "task" => aida_core::RequirementType::Task,
        "spike" => aida_core::RequirementType::Spike,
        "sprint" => aida_core::RequirementType::Sprint,
        "folder" => aida_core::RequirementType::Folder,
        "meta" => aida_core::RequirementType::Meta,
        _ => aida_core::RequirementType::Functional,
    }
}

// ============================================================================
// V2 legacy handlers (native JSON matching TypeScript types)
// ============================================================================

// trace:FR-0227 | ai:claude
async fn list_requirements_v2_legacy(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<RequirementsListQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(requirements_v2_response(&store.requirements, &query)))
}

async fn get_requirement_v2_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    let req = find_requirement(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {id}"),
        )
    })?;
    Ok(Json(req.clone()))
}

#[derive(Deserialize)]
struct UpdateRequirementV2Request {
    status: Option<String>,
    priority: Option<String>,
    title: Option<String>,
    description: Option<String>,
    owner: Option<String>,
    feature: Option<String>,
    tags: Option<Vec<String>>,
    req_type: Option<String>,
    custom_fields: Option<std::collections::HashMap<String, String>>,
    archived: Option<bool>,
}

async fn update_requirement_v2_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateRequirementV2Request>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let mut store = state.store.write().await;
    let idx = find_requirement_index(&store, &id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {id}"),
        )
    })?;

    if let Some(status) = &body.status {
        // BUG-1637: through the one shared status-history helper.
        // trace:BUG-1637 | ai:claude
        aida_core::conflict::set_status_recorded(
            &mut store.requirements[idx],
            parse_status(status),
            REST_STATUS_AUTHOR,
        );
    }
    if let Some(priority) = &body.priority {
        store.requirements[idx].priority = parse_priority(priority);
    }
    if let Some(title) = &body.title {
        store.requirements[idx].title = title.clone();
    }
    if let Some(description) = &body.description {
        store.requirements[idx].description = description.clone();
    }
    if let Some(owner) = &body.owner {
        store.requirements[idx].owner = owner.clone();
    }
    if let Some(feature) = &body.feature {
        store.requirements[idx].feature = feature.clone();
    }
    if let Some(tags) = &body.tags {
        store.requirements[idx].tags = tags.iter().cloned().collect();
    }
    if let Some(req_type) = &body.req_type {
        store.requirements[idx].req_type = parse_req_type(req_type);
    }
    if let Some(custom_fields) = body.custom_fields {
        store.requirements[idx].custom_fields.extend(custom_fields);
    }
    if let Some(archived) = body.archived {
        store.requirements[idx].archived = archived;
    }
    store.requirements[idx].modified_at = chrono::Utc::now();

    let updated = store.requirements[idx].clone();

    // Persist changes
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    drop(store);
    state.mark_saved().await;

    Ok(Json(updated))
}

#[derive(Deserialize)]
struct CreateRequirementV2Request {
    title: String,
    description: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    owner: Option<String>,
    feature: Option<String>,
    req_type: Option<String>,
    tags: Option<Vec<String>>,
    custom_fields: Option<std::collections::HashMap<String, String>>,
}

async fn create_requirement_v2_legacy(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<CreateRequirementV2Request>,
) -> Result<(StatusCode, Json<models::Requirement>), (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let mut store = state.store.write().await;

    let mut new_req = aida_core::Requirement::new(body.title, body.description.unwrap_or_default());
    new_req.status = parse_status(&body.status.unwrap_or_else(|| "Draft".to_string()));
    new_req.priority = parse_priority(&body.priority.unwrap_or_else(|| "Medium".to_string()));
    new_req.req_type = parse_req_type(&body.req_type.unwrap_or_else(|| "Functional".to_string()));
    new_req.owner = body.owner.unwrap_or_default();
    new_req.feature = body.feature.unwrap_or_else(|| "Uncategorized".to_string());
    if let Some(tags) = body.tags {
        new_req.tags = tags.into_iter().collect();
    }
    if let Some(custom_fields) = body.custom_fields {
        new_req.custom_fields = custom_fields;
    }

    let feature_prefix = store
        .features
        .iter()
        .find(|f| f.name == new_req.feature)
        .map(|f| f.prefix.clone());
    let type_prefix = store
        .type_definitions
        .iter()
        .find(|td| {
            td.name
                == new_req
                    .req_type
                    .to_string()
                    .replace(" ", "")
                    .replace("-", "")
        })
        .and_then(|td| td.prefix.clone());

    store.add_requirement_with_id(new_req, feature_prefix.as_deref(), type_prefix.as_deref());

    let added = store
        .requirements
        .last()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to add requirement",
            )
        })?
        .clone();

    drop(store);
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload.
    state.save_current().await.map_err(save_api_error)?;
    state.mark_saved().await;

    Ok((StatusCode::CREATED, Json(added)))
}

async fn search_requirements_v2_legacy(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Vec<models::Requirement>>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    let search_text = query.q.unwrap_or_default().to_lowercase();

    let search_title = query.search_title.unwrap_or(true);
    let search_description = query.search_description.unwrap_or(true);
    let search_comments = query.search_comments.unwrap_or(false);
    let search_spec_id = query.search_spec_id.unwrap_or(true);

    let mut results: Vec<_> = store
        .requirements
        .iter()
        .filter(|req| {
            if !query.include_archived.unwrap_or(false) && req.archived {
                return false;
            }
            if let Some(ref status) = query.status {
                if format!("{:?}", req.status).to_lowercase() != status.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref req_type) = query.req_type {
                if format!("{:?}", req.req_type).to_lowercase() != req_type.to_lowercase() {
                    return false;
                }
            }
            if let Some(ref feature) = query.feature {
                if req.feature.to_lowercase() != feature.to_lowercase() {
                    return false;
                }
            }
            if search_text.is_empty() {
                return true;
            }
            let mut matched = false;
            if search_title && req.title.to_lowercase().contains(&search_text) {
                matched = true;
            }
            if search_description && req.description.to_lowercase().contains(&search_text) {
                matched = true;
            }
            if search_spec_id {
                if let Some(ref spec_id) = req.spec_id {
                    if spec_id.to_lowercase().contains(&search_text) {
                        matched = true;
                    }
                }
            }
            if search_comments {
                for comment in &req.comments {
                    if comment.content.to_lowercase().contains(&search_text) {
                        matched = true;
                        break;
                    }
                }
            }
            matched
        })
        .cloned()
        .collect();

    if let Some(limit) = query.limit {
        if limit > 0 {
            results = results.into_iter().take(limit as usize).collect();
        }
    }

    Ok(Json(results))
}

// ============================================================================
// Reload handler (legacy)
// ============================================================================

async fn reload_legacy(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    match state.reload().await {
        Ok(count) => Ok(Json(serde_json::json!({
            "reloaded": true,
            "requirements": count
        }))),
        Err(e) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Reload failed: {}", e),
        )),
    }
}

// ============================================================================
// Sprint assignment handlers (legacy)
// ============================================================================

#[derive(Deserialize)]
struct SprintAssignRequest {
    sprint_id: String,
    username: Option<String>,
}

async fn assign_sprint_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<SprintAssignRequest>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let mut store = state.store.write().await;

    // Look up the requirement to assign
    let req_id = {
        let req = find_requirement(&store, &id).ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Requirement not found: {id}"),
            )
        })?;
        req.id
    };

    // Look up the sprint
    let sprint_id = {
        let sprint = find_requirement(&store, &body.sprint_id).ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Sprint not found: {}", body.sprint_id),
            )
        })?;
        if sprint.req_type != aida_core::RequirementType::Sprint {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("Target {} is not a Sprint", body.sprint_id),
            ));
        }
        sprint.id
    };

    let username = body.username.unwrap_or_else(|| "web-user".to_string());
    store.assign_to_sprint(req_id, sprint_id, &username);

    let updated = find_requirement(&store, &id)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Requirement disappeared after assignment",
            )
        })?
        .clone();

    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    drop(store);
    state.mark_saved().await;

    Ok(Json(updated))
}

async fn remove_sprint_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let mut store = state.store.write().await;

    let req_id = {
        let req = find_requirement(&store, &id).ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Requirement not found: {id}"),
            )
        })?;
        req.id
    };

    store.remove_from_sprint(req_id, "web-user");

    let updated = find_requirement(&store, &id)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Requirement disappeared after removal",
            )
        })?
        .clone();

    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    drop(store);
    state.mark_saved().await;

    Ok(Json(updated))
}

// ============================================================================
// Parent assignment handler (legacy)
// ============================================================================

// trace:STORY-0375 | ai:claude
#[derive(Deserialize)]
struct SetParentRequest {
    parent_id: Option<String>,
}

async fn set_parent_legacy(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<SetParentRequest>,
) -> Result<Json<models::Requirement>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let mut store = state.store.write().await;

    // Look up the child requirement
    let child_id = {
        let req = find_requirement(&store, &id).ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Requirement not found: {id}"),
            )
        })?;
        req.id
    };

    match body.parent_id {
        Some(pid) => {
            // Resolve parent to UUID
            let parent_id = {
                let parent = find_requirement(&store, &pid).ok_or_else(|| {
                    ApiError::new(StatusCode::NOT_FOUND, format!("Parent not found: {pid}"))
                })?;
                parent.id
            };

            // set_relationship removes any existing Parent relationship first
            store
                .set_relationship(
                    &child_id,
                    aida_core::RelationshipType::Parent,
                    &parent_id,
                    true,
                )
                .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        }
        None => {
            // Remove existing Parent relationship if any
            let parent_target: Option<uuid::Uuid> = {
                let req = find_requirement(&store, &id).ok_or_else(|| {
                    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Requirement disappeared")
                })?;
                req.relationships
                    .iter()
                    .find(|r| r.rel_type == aida_core::RelationshipType::Parent)
                    .map(|r| r.target_id)
            };
            if let Some(target) = parent_target {
                let _ = store.remove_relationship(
                    &child_id,
                    &aida_core::RelationshipType::Parent,
                    &target,
                    true,
                );
            }
        }
    }

    let updated = find_requirement(&store, &id)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Requirement disappeared after update",
            )
        })?
        .clone();

    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    drop(store);
    state.mark_saved().await;

    Ok(Json(updated))
}

// ============================================================================
// Skills browser handlers
// ============================================================================

#[derive(Serialize)]
struct SkillInfo {
    name: String,
    description: String,
    kind: String,
    content: String,
}

#[derive(Serialize)]
struct SkillDetail {
    name: String,
    description: String,
    kind: String,
    content: String,
    allowed_tools: Vec<String>,
}

#[derive(Deserialize)]
struct UpdateSkillRequest {
    content: String,
}

/// Parse YAML frontmatter from a markdown file.
/// Returns (name, description, allowed_tools, full_content).
fn parse_skill_frontmatter(content: &str) -> (String, String, Vec<String>) {
    if !content.starts_with("---") {
        return (String::new(), String::new(), Vec::new());
    }
    // Find closing ---
    if let Some(end) = content[3..].find("\n---") {
        let yaml_block = &content[3..3 + end].trim();
        let mut name = String::new();
        let mut description = String::new();
        let mut allowed_tools = Vec::new();
        let mut in_tools = false;

        for line in yaml_block.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("name:") {
                name = trimmed
                    .strip_prefix("name:")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                in_tools = false;
            } else if trimmed.starts_with("description:") {
                description = trimmed
                    .strip_prefix("description:")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                in_tools = false;
            } else if trimmed.starts_with("allowed-tools:") {
                in_tools = true;
            } else if in_tools && trimmed.starts_with("- ") {
                allowed_tools.push(trimmed.strip_prefix("- ").unwrap_or("").trim().to_string());
            } else if !trimmed.starts_with('-') {
                in_tools = false;
            }
        }

        (name, description, allowed_tools)
    } else {
        (String::new(), String::new(), Vec::new())
    }
}

/// Get the .claude directory relative to the project root (database parent)
fn claude_dir(state: &ServerState) -> PathBuf {
    project_root(state).join(".claude")
}

/// Get the project root directory, derived from the database path.
/// For directory-based backends (git), the path itself IS the project root.
/// For file-based backends (sqlite/yaml), the parent directory is the project root.
fn project_root(state: &ServerState) -> PathBuf {
    let db_path = std::path::Path::new(state.backend.path());
    // If the backend path is a directory (git store), use it directly
    if db_path.is_dir() {
        return db_path.to_path_buf();
    }
    // For file-based backends, use the parent directory
    if let Some(parent) = db_path.parent() {
        if parent.as_os_str().is_empty() {
            std::env::current_dir().unwrap_or_default()
        } else {
            parent.to_path_buf()
        }
    } else {
        std::env::current_dir().unwrap_or_default()
    }
}

/// Scan a directory for .md files and return skill info entries
fn scan_skill_dir(dir: &std::path::Path, kind: &str) -> Vec<(SkillInfo, PathBuf)> {
    let mut results = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return results,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let file_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let (fm_name, description, _) = parse_skill_frontmatter(&content);
        let name = if fm_name.is_empty() {
            file_name
        } else {
            fm_name
        };
        // For commands without frontmatter, extract description from first non-empty, non-heading line
        let desc = if description.is_empty() {
            content
                .lines()
                .skip_while(|l| l.starts_with("---"))
                .skip_while(|l| l.trim().is_empty() || l.starts_with('#'))
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
                .to_string()
        } else {
            description
        };
        results.push((
            SkillInfo {
                name,
                description: desc,
                kind: kind.to_string(),
                content,
            },
            path,
        ));
    }
    results.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    results
}

async fn list_skills(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<Vec<SkillInfo>>, (StatusCode, Json<ApiError>)> {
    let base = claude_dir(&state);
    let mut all: Vec<SkillInfo> = Vec::new();

    for (info, _) in scan_skill_dir(&base.join("skills"), "skill") {
        all.push(info);
    }
    for (info, _) in scan_skill_dir(&base.join("commands"), "command") {
        all.push(info);
    }

    Ok(Json(all))
}

async fn get_skill(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Result<Json<SkillDetail>, (StatusCode, Json<ApiError>)> {
    let base = claude_dir(&state);

    // Search skills then commands
    let dirs = [
        (base.join("skills"), "skill"),
        (base.join("commands"), "command"),
    ];

    for (dir, kind) in &dirs {
        let path = dir.join(format!("{}.md", name));
        if path.exists() {
            let content = std::fs::read_to_string(&path)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let (fm_name, description, allowed_tools) = parse_skill_frontmatter(&content);
            let skill_name = if fm_name.is_empty() {
                name.clone()
            } else {
                fm_name
            };
            let desc = if description.is_empty() {
                content
                    .lines()
                    .skip_while(|l| l.starts_with("---"))
                    .skip_while(|l| l.trim().is_empty() || l.starts_with('#'))
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_string()
            } else {
                description
            };
            return Ok(Json(SkillDetail {
                name: skill_name,
                description: desc,
                kind: kind.to_string(),
                content,
                allowed_tools,
            }));
        }
    }

    Err(ApiError::new(
        StatusCode::NOT_FOUND,
        format!("Skill not found: {name}"),
    ))
}

async fn update_skill(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
    Json(body): Json<UpdateSkillRequest>,
) -> Result<Json<SkillDetail>, (StatusCode, Json<ApiError>)> {
    let base = claude_dir(&state);

    let dirs = [
        (base.join("skills"), "skill"),
        (base.join("commands"), "command"),
    ];

    for (dir, kind) in &dirs {
        let path = dir.join(format!("{}.md", name));
        if path.exists() {
            // Resolve symlinks so we write to the master template
            let real_path = std::fs::canonicalize(&path)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

            std::fs::write(&real_path, &body.content)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

            let (fm_name, description, allowed_tools) = parse_skill_frontmatter(&body.content);
            let skill_name = if fm_name.is_empty() {
                name.clone()
            } else {
                fm_name
            };
            let desc = if description.is_empty() {
                body.content
                    .lines()
                    .skip_while(|l| l.starts_with("---"))
                    .skip_while(|l| l.trim().is_empty() || l.starts_with('#'))
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_string()
            } else {
                description
            };

            return Ok(Json(SkillDetail {
                name: skill_name,
                description: desc,
                kind: kind.to_string(),
                content: body.content,
                allowed_tools,
            }));
        }
    }

    Err(ApiError::new(
        StatusCode::NOT_FOUND,
        format!("Skill not found: {name}"),
    ))
}

// ============================================================================
// Docs browser handlers
// ============================================================================

#[derive(Serialize)]
struct DocInfo {
    name: String,
    title: String,
    path: String,
    section: String,
}

#[derive(Serialize)]
struct DocDetail {
    name: String,
    title: String,
    path: String,
    section: String,
    content: String,
}

/// Extract the first `# heading` from markdown content
fn extract_md_title(content: &str) -> String {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("# ") {
            return heading.trim().to_string();
        }
    }
    String::new()
}

/// Get the docs/ directory relative to cwd
fn docs_dir(state: &ServerState) -> PathBuf {
    project_root(state).join("docs")
}

/// Recursively scan for .md files under a directory
fn scan_docs_recursive(dir: &std::path::Path, base: &std::path::Path) -> Vec<DocInfo> {
    let mut results = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return results,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            results.extend(scan_docs_recursive(&path, base));
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let rel_path = path.strip_prefix(base).unwrap_or(&path);
        let rel_str = rel_path.to_string_lossy().to_string();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        let title = extract_md_title(&content);
        let title = if title.is_empty() {
            name.clone()
        } else {
            title
        };
        let section = if rel_str.starts_with("plans/") || rel_str.starts_with("plans\\") {
            "plans".to_string()
        } else {
            "docs".to_string()
        };
        results.push(DocInfo {
            name,
            title,
            path: rel_str,
            section,
        });
    }
    results.sort_by(|a, b| a.path.cmp(&b.path));
    results
}

async fn list_docs(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<Vec<DocInfo>>, (StatusCode, Json<ApiError>)> {
    let base = docs_dir(&state);
    if !base.exists() {
        return Ok(Json(Vec::new()));
    }
    Ok(Json(scan_docs_recursive(&base, &base)))
}

async fn get_doc(
    State(state): State<Arc<ServerState>>,
    Path(rel_path): Path<String>,
) -> Result<Json<DocDetail>, (StatusCode, Json<ApiError>)> {
    let base = docs_dir(&state);
    let file_path = base.join(&rel_path);

    // Prevent path traversal
    let canonical = file_path
        .canonicalize()
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, format!("Doc not found: {rel_path}")))?;
    let canonical_base = base
        .canonicalize()
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "Docs directory not found"))?;
    if !canonical.starts_with(&canonical_base) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "Invalid path"));
    }

    let content = std::fs::read_to_string(&canonical)
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, format!("Doc not found: {rel_path}")))?;

    let name = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let title = extract_md_title(&content);
    let title = if title.is_empty() {
        name.clone()
    } else {
        title
    };
    let section = if rel_path.starts_with("plans/") || rel_path.starts_with("plans\\") {
        "plans".to_string()
    } else {
        "docs".to_string()
    };

    Ok(Json(DocDetail {
        name,
        title,
        path: rel_path,
        section,
        content,
    }))
}

// ============================================================================
// Settings handlers
// ============================================================================

// trace:TASK-0001 | ai:claude
#[derive(Deserialize)]
struct UpdateMetadataRequest {
    name: Option<String>,
    title: Option<String>,
    description: Option<String>,
}

#[derive(Serialize)]
struct MetadataResponse {
    name: String,
    title: String,
    description: String,
}

async fn get_settings_metadata(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<MetadataResponse>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(MetadataResponse {
        name: store.name.clone(),
        title: store.title.clone(),
        description: store.description.clone(),
    }))
}

async fn update_settings_metadata(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<UpdateMetadataRequest>,
) -> Result<Json<MetadataResponse>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    if let Some(name) = body.name {
        store.name = name;
    }
    if let Some(title) = body.title {
        store.title = title;
    }
    if let Some(description) = body.description {
        store.description = description;
    }
    let resp = MetadataResponse {
        name: store.name.clone(),
        title: store.title.clone(),
        description: store.description.clone(),
    };
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(resp))
}

// --- Relationship definitions ---

async fn list_relationship_defs(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<Vec<models::RelationshipDefinition>>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(store.relationship_definitions.clone()))
}

async fn create_relationship_def(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<models::RelationshipDefinition>,
) -> Result<(StatusCode, Json<models::RelationshipDefinition>), (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    store
        .add_relationship_definition(body.clone())
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let created = store
        .relationship_definitions
        .last()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve created definition",
            )
        })?;
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn update_relationship_def(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
    Json(body): Json<models::RelationshipDefinition>,
) -> Result<Json<models::RelationshipDefinition>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    store
        .update_relationship_definition(&name, body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let updated = store
        .relationship_definitions
        .iter()
        .find(|d| d.name == name.to_lowercase())
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Definition not found after update",
            )
        })?;
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(updated))
}

async fn delete_relationship_def(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    store
        .remove_relationship_definition(&name)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(serde_json::json!({"message": "Deleted"})))
}

// --- Type definitions ---

async fn list_type_defs(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<Vec<models::CustomTypeDefinition>>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(store.type_definitions.clone()))
}

async fn create_type_def(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<models::CustomTypeDefinition>,
) -> Result<(StatusCode, Json<models::CustomTypeDefinition>), (StatusCode, Json<ApiError>)> {
    if body.name.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Type name cannot be empty",
        ));
    }
    let mut store = state.store.write().await;
    if store
        .type_definitions
        .iter()
        .any(|d| d.name.eq_ignore_ascii_case(&body.name))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("Type definition '{}' already exists", body.name),
        ));
    }
    let def = models::CustomTypeDefinition {
        built_in: false,
        ..body
    };
    store.type_definitions.push(def.clone());
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok((StatusCode::CREATED, Json(def)))
}

async fn update_type_def(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
    Json(body): Json<models::CustomTypeDefinition>,
) -> Result<Json<models::CustomTypeDefinition>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    let def = store
        .type_definitions
        .iter_mut()
        .find(|d| d.name.eq_ignore_ascii_case(&name))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Type definition '{}' not found", name),
            )
        })?;

    if def.built_in {
        // For built-in types, only update non-critical fields
        def.display_name = body.display_name;
        def.description = body.description;
        def.color = body.color;
        def.statuses = body.statuses;
        def.priorities = body.priorities;
        def.custom_fields = body.custom_fields;
    } else {
        let was_name = def.name.clone();
        *def = models::CustomTypeDefinition {
            name: was_name,
            built_in: false,
            ..body
        };
    }
    let updated = def.clone();
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(updated))
}

async fn delete_type_def(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    let def = store
        .type_definitions
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(&name))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Type definition '{}' not found", name),
            )
        })?;
    if def.built_in {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("Cannot delete built-in type '{}'", name),
        ));
    }
    store
        .type_definitions
        .retain(|d| !d.name.eq_ignore_ascii_case(&name));
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(serde_json::json!({"message": "Deleted"})))
}

// --- Reaction definitions ---

async fn list_reaction_defs(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<Vec<models::ReactionDefinition>>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(store.reaction_definitions.clone()))
}

async fn create_reaction_def(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<models::ReactionDefinition>,
) -> Result<(StatusCode, Json<models::ReactionDefinition>), (StatusCode, Json<ApiError>)> {
    if body.name.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Reaction name cannot be empty",
        ));
    }
    let mut store = state.store.write().await;
    if store
        .reaction_definitions
        .iter()
        .any(|d| d.name.eq_ignore_ascii_case(&body.name))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("Reaction '{}' already exists", body.name),
        ));
    }
    let def = models::ReactionDefinition {
        built_in: false,
        ..body
    };
    store.reaction_definitions.push(def.clone());
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok((StatusCode::CREATED, Json(def)))
}

async fn update_reaction_def(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
    Json(body): Json<models::ReactionDefinition>,
) -> Result<Json<models::ReactionDefinition>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    let def = store
        .reaction_definitions
        .iter_mut()
        .find(|d| d.name.eq_ignore_ascii_case(&name))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Reaction '{}' not found", name),
            )
        })?;

    if def.built_in {
        // For built-in reactions, only update non-critical fields
        def.emoji = body.emoji;
        def.label = body.label;
        def.description = body.description;
    } else {
        let was_name = def.name.clone();
        *def = models::ReactionDefinition {
            name: was_name,
            built_in: false,
            ..body
        };
    }
    let updated = def.clone();
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(updated))
}

async fn delete_reaction_def(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    let def = store
        .reaction_definitions
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(&name))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("Reaction '{}' not found", name),
            )
        })?;
    if def.built_in {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("Cannot delete built-in reaction '{}'", name),
        ));
    }
    store
        .reaction_definitions
        .retain(|d| !d.name.eq_ignore_ascii_case(&name));
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(serde_json::json!({"message": "Deleted"})))
}

// --- ID config ---

async fn get_id_config(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<models::IdConfiguration>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(store.id_config.clone()))
}

async fn update_id_config(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<models::IdConfiguration>,
) -> Result<Json<models::IdConfiguration>, (StatusCode, Json<ApiError>)> {
    let mut store = state.store.write().await;
    store.id_config = body;
    let updated = store.id_config.clone();
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(updated))
}

// --- Prefixes ---

#[derive(Serialize, Deserialize)]
struct PrefixConfigResponse {
    allowed_prefixes: Vec<String>,
    restrict_prefixes: bool,
}

async fn get_prefixes(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<PrefixConfigResponse>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;
    Ok(Json(PrefixConfigResponse {
        allowed_prefixes: store.allowed_prefixes.clone(),
        restrict_prefixes: store.restrict_prefixes,
    }))
}

async fn update_prefixes(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<PrefixConfigResponse>,
) -> Result<Json<PrefixConfigResponse>, (StatusCode, Json<ApiError>)> {
    // Validate prefixes are non-empty uppercase strings
    for prefix in &body.allowed_prefixes {
        if prefix.trim().is_empty() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Prefix cannot be empty",
            ));
        }
        if prefix != &prefix.to_uppercase() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("Prefix '{}' must be uppercase", prefix),
            ));
        }
    }
    // Check for duplicates
    let mut seen = std::collections::HashSet::new();
    for prefix in &body.allowed_prefixes {
        if !seen.insert(prefix) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("Duplicate prefix '{}'", prefix),
            ));
        }
    }
    let mut store = state.store.write().await;
    store.allowed_prefixes = body.allowed_prefixes;
    store.restrict_prefixes = body.restrict_prefixes;
    let resp = PrefixConfigResponse {
        allowed_prefixes: store.allowed_prefixes.clone(),
        restrict_prefixes: store.restrict_prefixes,
    };
    // trace:BUG-1612 | ai:claude — conflict = 409 + reload; never log-and-succeed.
    state.save_store(&mut store).map_err(save_api_error)?;
    Ok(Json(resp))
}

// ============================================================================
// Queue endpoints (STORY-0367)
// ============================================================================
// trace:STORY-0367 | ai:claude

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueAddRequest {
    requirement_id: String,
    position: Option<String>,
    note: Option<String>,
    added_by: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueUpdateRequest {
    position: Option<i64>,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueReorderRequest {
    items: Vec<QueueReorderItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueReorderItem {
    requirement_id: String,
    position: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueListQuery {
    include_completed: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueueEntryResponse {
    requirement_id: String,
    spec_id: Option<String>,
    title: String,
    status: String,
    priority: String,
    req_type: String,
    position: i64,
    added_by: String,
    note: Option<String>,
    added_at: String,
}

#[derive(Serialize)]
struct QueueListResponse {
    entries: Vec<QueueEntryResponse>,
    total: usize,
}

fn enrich_queue_entry(
    entry: &QueueEntry,
    store: &aida_core::RequirementsStore,
) -> QueueEntryResponse {
    let req = store
        .requirements
        .iter()
        .find(|r| r.id == entry.requirement_id);
    QueueEntryResponse {
        requirement_id: entry.requirement_id.to_string(),
        spec_id: req.and_then(|r| r.spec_id.clone()),
        title: req
            .map(|r| r.title.clone())
            .unwrap_or_else(|| "(deleted)".to_string()),
        status: req
            .map(|r| format!("{:?}", r.status))
            .unwrap_or_else(|| "Unknown".to_string()),
        priority: req
            .map(|r| format!("{:?}", r.priority))
            .unwrap_or_else(|| "Medium".to_string()),
        req_type: req
            .map(|r| format!("{:?}", r.req_type))
            .unwrap_or_else(|| "Task".to_string()),
        position: entry.position,
        added_by: entry.added_by.clone(),
        note: entry.note.clone(),
        added_at: entry.added_at.to_rfc3339(),
    }
}

async fn queue_list(
    State(state): State<Arc<ServerState>>,
    Path(user_id): Path<String>,
    Query(query): Query<QueueListQuery>,
) -> Result<Json<QueueListResponse>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let include_completed = query.include_completed.unwrap_or(false);

    let entries = state
        .backend
        .queue_list(&user_id, include_completed)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let store = state.store.read().await;
    let response_entries: Vec<QueueEntryResponse> = entries
        .iter()
        .map(|e| enrich_queue_entry(e, &store))
        .collect();
    let total = response_entries.len();

    Ok(Json(QueueListResponse {
        entries: response_entries,
        total,
    }))
}

async fn queue_add(
    State(state): State<Arc<ServerState>>,
    Path(user_id): Path<String>,
    Json(body): Json<QueueAddRequest>,
) -> Result<(StatusCode, Json<QueueEntryResponse>), (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;

    // Resolve requirement_id (UUID or spec_id)
    let req = find_requirement(&store, &body.requirement_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", body.requirement_id),
        )
    })?;
    let requirement_id = req.id;

    // Compute position (i64::MAX = sentinel for "auto-append to bottom")
    let position = match body.position.as_deref() {
        Some("top") => {
            let existing = state
                .backend
                .queue_list(&user_id, true)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            existing.first().map(|e| e.position - 1000).unwrap_or(1000)
        }
        Some(n) if n != "bottom" => n.parse::<i64>().unwrap_or(i64::MAX),
        _ => i64::MAX, // bottom or unspecified: queue_add auto-assigns max+1000
    };

    let added_by = body.added_by.unwrap_or_else(|| user_id.clone());

    let entry = QueueEntry {
        user_id: user_id.clone(),
        requirement_id,
        position,
        added_by,
        note: body.note.clone(),
        added_at: chrono::Utc::now(),
        // REST API doesn't yet expose role/scope/session routing;
        // pass-through fields when caller supplies them via JSON body
        // in a future iteration.
        for_role: None,
        for_scope: None,
        for_session: None,
        added_by_machine: None,
        advisor_scope_stamp: None,
    };

    state
        .backend
        .queue_add(entry)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Read back the actual stored entry (position may have been auto-assigned)
    let entries = state
        .backend
        .queue_list(&user_id, true)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let saved = entries
        .iter()
        .find(|e| e.requirement_id == requirement_id)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Entry not found after save",
            )
        })?;

    let response = enrich_queue_entry(saved, &store);
    Ok((StatusCode::CREATED, Json(response)))
}

async fn queue_remove(
    State(state): State<Arc<ServerState>>,
    Path((user_id, req_id)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;

    let requirement_id = if let Ok(uuid) = uuid::Uuid::parse_str(&req_id) {
        uuid
    } else if let Some(req) = find_requirement(&store, &req_id) {
        req.id
    } else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", req_id),
        ));
    };

    drop(store);

    state
        .backend
        .queue_remove(&user_id, &requirement_id)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

async fn queue_update(
    State(state): State<Arc<ServerState>>,
    Path((user_id, req_id)): Path<(String, String)>,
    Json(body): Json<QueueUpdateRequest>,
) -> Result<Json<QueueEntryResponse>, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;

    let requirement_id = if let Ok(uuid) = uuid::Uuid::parse_str(&req_id) {
        uuid
    } else if let Some(req) = find_requirement(&store, &req_id) {
        req.id
    } else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("Requirement not found: {}", req_id),
        ));
    };

    // Get current entry
    let entries = state
        .backend
        .queue_list(&user_id, true)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let current = entries
        .iter()
        .find(|e| e.requirement_id == requirement_id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Entry not in queue"))?;

    let mut updated = current.clone();
    if let Some(position) = body.position {
        updated.position = position;
    }
    if let Some(note) = body.note {
        updated.note = if note.is_empty() { None } else { Some(note) };
    }

    state
        .backend
        .queue_add(updated.clone())
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let response = enrich_queue_entry(&updated, &store);
    Ok(Json(response))
}

async fn queue_reorder(
    State(state): State<Arc<ServerState>>,
    Path(user_id): Path<String>,
    Json(body): Json<QueueReorderRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    state.check_reload().await;
    let store = state.store.read().await;

    let items: Vec<(uuid::Uuid, i64)> = body
        .items
        .iter()
        .filter_map(|item| {
            let uuid = if let Ok(uuid) = uuid::Uuid::parse_str(&item.requirement_id) {
                uuid
            } else if let Some(req) = find_requirement(&store, &item.requirement_id) {
                req.id
            } else {
                return None;
            };
            Some((uuid, item.position))
        })
        .collect();

    drop(store);

    state
        .backend
        .queue_reorder(&user_id, &items)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

// ============================================================================
// Analytics
// ============================================================================

async fn get_analytics(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<aida_core::analytics::AnalyticsReport>, (StatusCode, Json<ApiError>)> {
    let store = state
        .backend
        .load()
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let report = aida_core::analytics::compute_analytics(&store.requirements);
    Ok(Json(report))
}

// ============================================================================
// Jira Sync
// ============================================================================

#[derive(Serialize)]
struct JiraSyncItem {
    aida_id: String,
    aida_title: String,
    aida_status: String,
    jira_key: String,
    jira_status: Option<String>,
    jira_summary: Option<String>,
    sync_status: String, // "in_sync", "drifted", "error"
    diffs: Vec<JiraSyncDiff>,
}

#[derive(Serialize)]
struct JiraSyncDiff {
    field: String,
    aida_value: String,
    jira_value: String,
}

#[derive(Serialize)]
struct JiraSyncResponse {
    items: Vec<JiraSyncItem>,
    total: usize,
    in_sync: usize,
    drifted: usize,
    errors: usize,
}

async fn get_jira_sync(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<JiraSyncResponse>, (StatusCode, Json<ApiError>)> {
    let store = state
        .backend
        .load()
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Find linked requirements (title starts with [KEY-N])
    let linked: Vec<(&aida_core::Requirement, String)> = store
        .requirements
        .iter()
        .filter_map(|r| {
            if r.title.starts_with('[') {
                if let Some(end) = r.title.find(']') {
                    let key = &r.title[1..end];
                    if key.contains('-')
                        && key
                            .split('-')
                            .next_back()
                            .map(|n| n.parse::<u64>().is_ok())
                            .unwrap_or(false)
                    {
                        return Some((r, key.to_string()));
                    }
                }
            }
            None
        })
        .collect();

    // Try to load Jira config and check issues
    let config = aida_core::JiraConfig::load()
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut items = Vec::new();
    let mut in_sync = 0;
    let mut drifted = 0;
    let mut errors = 0;

    if config.validate().is_ok() {
        let client = aida_core::JiraClient::new(config.clone())
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        for (req, jira_key) in &linked {
            match client.get_issue(jira_key).await {
                Ok(issue) => {
                    let mut diffs = Vec::new();
                    let aida_title = req
                        .title
                        .strip_prefix(&format!("[{}] ", jira_key))
                        .unwrap_or(&req.title);

                    if aida_title != issue.summary() {
                        diffs.push(JiraSyncDiff {
                            field: "title".into(),
                            aida_value: aida_title.to_string(),
                            jira_value: issue.summary().to_string(),
                        });
                    }

                    let expected_status = config.map_status(&req.effective_status());
                    if expected_status != issue.status_name() {
                        diffs.push(JiraSyncDiff {
                            field: "status".into(),
                            aida_value: format!(
                                "{} (→{})",
                                req.effective_status(),
                                expected_status
                            ),
                            jira_value: issue.status_name().to_string(),
                        });
                    }

                    let status = if diffs.is_empty() {
                        in_sync += 1;
                        "in_sync"
                    } else {
                        drifted += 1;
                        "drifted"
                    };

                    items.push(JiraSyncItem {
                        aida_id: req.display_id(),
                        aida_title: aida_title.to_string(),
                        aida_status: req.effective_status(),
                        jira_key: jira_key.clone(),
                        jira_status: Some(issue.status_name().to_string()),
                        jira_summary: Some(issue.summary().to_string()),
                        sync_status: status.into(),
                        diffs,
                    });
                }
                Err(e) => {
                    errors += 1;
                    items.push(JiraSyncItem {
                        aida_id: req.display_id(),
                        aida_title: req.title.clone(),
                        aida_status: req.effective_status(),
                        jira_key: jira_key.clone(),
                        jira_status: None,
                        jira_summary: None,
                        sync_status: "error".into(),
                        diffs: vec![JiraSyncDiff {
                            field: "connection".into(),
                            aida_value: "".into(),
                            jira_value: e.to_string(),
                        }],
                    });
                }
            }
        }
    } else {
        // No Jira config — return linked items without checking
        for (req, jira_key) in &linked {
            items.push(JiraSyncItem {
                aida_id: req.display_id(),
                aida_title: req.title.clone(),
                aida_status: req.effective_status(),
                jira_key: jira_key.clone(),
                jira_status: None,
                jira_summary: None,
                sync_status: "unchecked".into(),
                diffs: Vec::new(),
            });
        }
    }

    Ok(Json(JiraSyncResponse {
        total: items.len(),
        in_sync,
        drifted,
        errors,
        items,
    }))
}

// ============================================================================
// Tests: team dashboard read endpoints (STORY-648, slice A).
//
// The handlers are thin: they resolve the store root from the backend path and
// delegate to aida-core's fully-unit-tested parsers. These tests exercise the
// server seam end-to-end through the legacy handlers — a backend whose project
// root carries nodes.toml + team.toml + a coordination claim → /team returns
// the grouped members with roles + active_claim; /coordination returns the
// claim with computed age/stale. Absent files → empty arrays, never an error.
// trace:STORY-648 | ai:claude
// ============================================================================
#[cfg(test)]
mod team_endpoint_tests {
    use super::*;
    use aida_core::db::create_backend;
    use aida_core::RequirementsStore;

    /// Build a `ServerState` backed by a YAML store inside `root`, so
    /// `project_root(state)` resolves to `root` (the parent of the db file).
    fn server_state_in(root: &std::path::Path) -> Arc<ServerState> {
        let db_path = root.join("store.yaml");
        let backend = create_backend(&db_path, None).expect("yaml backend");
        // Materialize the file so ServerState::new's load() succeeds.
        backend.save(&RequirementsStore::new()).expect("save store");
        Arc::new(ServerState::new(backend).expect("server state"))
    }

    fn write(path: &std::path::Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[tokio::test]
    async fn team_endpoint_returns_members_with_roles_and_active_claim() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("registry/nodes.toml"),
            r#"
[[nodes]]
id = "1"
user_id = 1
hostname = "imac"
clone_path = "/home/joe/ai/aida"
registered = "2026-06-17T01:00:00Z"

[[nodes]]
id = "2"
user_id = 2
hostname = "laptop"
clone_path = "/home/joe/ai/aida-b"
registered = "2026-06-17T02:00:00Z"
"#,
        );
        write(
            &root.join("registry/team.toml"),
            "[members]\n1 = \"advisor\"\n2 = \"implementer\"\n",
        );
        write(
            &root.join("coordination/leases/fr-1-abc.toml"),
            r#"
scope = "FR-1"
node_id = "2"
clone_path = "/home/joe/ai/aida-b"
host = "laptop"
pid = 4242
agent = "claude"
started_at = "2026-06-17T11:59:00Z"
heartbeat_at = "2026-06-17T11:59:00Z"
ttl_secs = 1800
"#,
        );

        let state = server_state_in(root);
        let resp = match get_team_legacy(State(state)).await {
            Ok(Json(r)) => r,
            Err(_) => panic!("team endpoint errored"),
        };

        assert_eq!(resp.members.len(), 2, "two distinct users");
        let advisor = resp.members.iter().find(|m| m.user_id == "1").unwrap();
        assert_eq!(advisor.role.as_deref(), Some("advisor"));
        assert!(advisor.active_claim.is_none(), "user 1 holds no claim");

        let implementer = resp.members.iter().find(|m| m.user_id == "2").unwrap();
        assert_eq!(implementer.role.as_deref(), Some("implementer"));
        assert_eq!(
            implementer.active_claim.as_deref(),
            Some("FR-1"),
            "user 2's lease shows as the active claim"
        );
    }

    #[tokio::test]
    async fn coordination_endpoint_returns_claim_with_age_and_stale() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Heartbeat must be RELATIVE to now, not a fixed timestamp: `stale` is
        // computed as (now - heartbeat) > ttl, so a hardcoded date silently
        // becomes stale once real time passes the TTL (a time-bomb that fails
        // this "fresh claim" case hours later). A recent heartbeat keeps it
        // fresh whenever the test runs.
        let recent = (chrono::Utc::now() - chrono::Duration::seconds(60))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        write(
            &root.join("coordination/leases/fr-1-abc.toml"),
            &format!(
                r#"
scope = "FR-1"
node_id = "2"
clone_path = "/home/joe/ai/aida-b"
host = "laptop"
pid = 4242
agent = "claude-implementer"
started_at = "{recent}"
heartbeat_at = "{recent}"
ttl_secs = 1800
"#
            ),
        );

        let state = server_state_in(root);
        let resp = match get_coordination_legacy(State(state)).await {
            Ok(Json(r)) => r,
            Err(_) => panic!("coordination endpoint errored"),
        };

        assert_eq!(resp.claims.len(), 1);
        let claim = &resp.claims[0];
        assert_eq!(claim.kind, "lease");
        assert_eq!(claim.scope.as_deref(), Some("FR-1"));
        assert_eq!(claim.holder_user, "2");
        assert_eq!(claim.host, "laptop");
        assert_eq!(claim.agent.as_deref(), Some("claude-implementer"));
        // age/stale are computed at read time; the claim is recent so it must
        // not be stale (its heartbeat is far younger than the 1800s TTL).
        assert!(!claim.stale, "a fresh claim is not stale");
        assert!(claim.age_secs >= 0);
    }

    #[tokio::test]
    async fn endpoints_return_empty_arrays_when_no_team_data() {
        let dir = tempfile::tempdir().unwrap();
        let state = server_state_in(dir.path());

        let team = match get_team_legacy(State(state.clone())).await {
            Ok(Json(r)) => r,
            Err(_) => panic!("team endpoint errored"),
        };
        assert!(team.members.is_empty(), "no nodes.toml → empty members");

        let coord = match get_coordination_legacy(State(state)).await {
            Ok(Json(r)) => r,
            Err(_) => panic!("coordination endpoint errored"),
        };
        assert!(coord.claims.is_empty(), "no claims → empty array");
    }

    // ── STORY-650: write endpoints (PUT assignee, PUT role) ─────────────────

    /// Build a `ServerState` backed by a SQLite store under `root/store/req.db`
    /// (sqlite supports the queue, unlike the YAML backend), seeded with `req`.
    /// `project_root(state)` then resolves to `root/store`, whose parent (`root`)
    /// is the mailbox project root. Returns (state, req_uuid).
    fn sqlite_state_with(
        root: &std::path::Path,
        req: aida_core::Requirement,
    ) -> (Arc<ServerState>, uuid::Uuid) {
        let store_dir = root.join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let db_path = store_dir.join("req.db");
        let backend = create_backend(&db_path, None).expect("sqlite backend");
        let mut store = RequirementsStore::new();
        let uuid = req.id;
        store.add_requirement(req);
        backend.save(&store).expect("save store");
        (
            Arc::new(ServerState::new(backend).expect("server state")),
            uuid,
        )
    }

    #[tokio::test]
    async fn put_assignee_sets_field_queues_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let req = aida_core::Requirement::new("Ship the thing".to_string(), "desc".to_string());
        let (state, uuid) = sqlite_state_with(root, req);

        let resp = match set_assignee_legacy(
            State(state.clone()),
            Path(uuid.to_string()),
            Json(SetAssigneeRequest {
                assignee: Some("alice".to_string()),
            }),
        )
        .await
        {
            Ok(Json(r)) => r,
            Err(_) => panic!("assignee endpoint errored"),
        };

        // 1. The returned requirement carries the new assignee.
        assert_eq!(resp.assignee.as_deref(), Some("alice"));

        // 2. The spec is routed into alice's queue.
        let queued = state
            .backend
            .queue_list("alice", false)
            .expect("queue list");
        assert!(
            queued.iter().any(|e| e.requirement_id == uuid),
            "the spec was added to alice's queue"
        );

        // 3. An assignment notification was written to alice's local mailbox.
        // The mailbox project root is the parent of the store dir (= `root`).
        let mailbox = aida_core::mailbox::local_mailbox_dir(root);
        let files: Vec<_> = std::fs::read_dir(&mailbox)
            .expect("mailbox dir exists")
            .flatten()
            // The creation nonce is not mail. trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(files.len(), 1, "exactly one mailbox message written");
        assert!(
            files[0].contains("alice") && files[0].contains("assigned"),
            "the message is the assignment FYI to alice: {}",
            files[0]
        );
    }

    #[tokio::test]
    async fn put_assignee_null_unassigns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut req =
            aida_core::Requirement::new("Already assigned".to_string(), "desc".to_string());
        req.assignee = Some("bob".to_string());
        let (state, uuid) = sqlite_state_with(root, req);

        let resp = match set_assignee_legacy(
            State(state.clone()),
            Path(uuid.to_string()),
            Json(SetAssigneeRequest { assignee: None }),
        )
        .await
        {
            Ok(Json(r)) => r,
            Err(_) => panic!("unassign errored"),
        };
        assert!(resp.assignee.is_none(), "assignee cleared");

        // Unassign sends no notification.
        let mailbox = aida_core::mailbox::local_mailbox_dir(root);
        assert!(
            std::fs::read_dir(&mailbox).map(|d| d.count()).unwrap_or(0) == 0,
            "unassign writes no mailbox message"
        );
    }

    #[tokio::test]
    async fn put_assignee_not_found_is_404() {
        let dir = tempfile::tempdir().unwrap();
        let req = aida_core::Requirement::new("x".to_string(), "y".to_string());
        let (state, _uuid) = sqlite_state_with(dir.path(), req);
        let status = match set_assignee_legacy(
            State(state),
            Path(uuid::Uuid::new_v4().to_string()),
            Json(SetAssigneeRequest {
                assignee: Some("alice".to_string()),
            }),
        )
        .await
        {
            Ok(_) => panic!("missing spec should error"),
            Err((status, _)) => status,
        };
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn put_role_requires_a_local_interactive_tty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store_dir = root.join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let db_path = store_dir.join("store.yaml");
        let backend = create_backend(&db_path, None).expect("yaml backend");
        backend.save(&RequirementsStore::new()).expect("save store");
        let state = Arc::new(ServerState::new(backend).expect("server state"));

        let (status, error) = match set_team_role_legacy(
            State(state.clone()),
            Path("alice".to_string()),
            Json(SetRoleRequest {
                role: "advisor".to_string(),
            }),
        )
        .await
        {
            Ok(_) => panic!("REST cannot perform a TTY-only seat write"),
            Err((status, error)) => (status, error),
        };
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(error.0.error.contains("interactive TTY"));
        let roster = aida_core::team::TeamRoster::load(&store_dir);
        assert_eq!(roster.role_for("alice"), None);
    }

    #[tokio::test]
    async fn put_role_rejects_unknown_role() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let db_path = store_dir.join("store.yaml");
        let backend = create_backend(&db_path, None).expect("yaml backend");
        backend.save(&RequirementsStore::new()).expect("save store");
        let state = Arc::new(ServerState::new(backend).expect("server state"));

        let status = match set_team_role_legacy(
            State(state),
            Path("alice".to_string()),
            Json(SetRoleRequest {
                role: "wizard".to_string(),
            }),
        )
        .await
        {
            Ok(_) => panic!("unknown role should be rejected"),
            Err((status, _)) => status,
        };
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// Initialize a minimal git repo in `dir` so the team.toml CAS write (which
    /// stages + commits) has a repository to operate in. No remote → `set_role_cas`
    /// takes the solo (local-only) path. trace:STORY-650
    fn init_git_store(dir: &std::path::Path) {
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git command");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        run(&["commit", "--allow-empty", "-q", "-m", "init"]);
    }
}

// ============================================================================
// BUG-571: the `?view=summary` projection on GET /api/v2/requirements. The
// summary must drop the heavy nested arrays (comments / history /
// processing_record) and the long description so the web list / board /
// dashboard views stop downloading the ~6.5MB full graph on every render.
// These tests exercise the pure `requirements_v2_response` projector.
// ============================================================================
#[cfg(test)]
mod summary_endpoint_tests {
    use super::*;
    use aida_core::models::{Comment, FieldChange, HistoryEntry, Requirement};

    fn heavy_requirement() -> Requirement {
        let mut r = Requirement::new(
            "A spec".to_string(),
            "A very long description that the summary deliberately drops to keep \
             the payload small."
                .to_string(),
        );
        r.spec_id = Some("BUG-571".to_string());
        r.comments
            .push(Comment::new("alice".to_string(), "a comment".to_string()));
        r.history.push(HistoryEntry::new(
            "alice".to_string(),
            vec![FieldChange {
                field_name: "status".to_string(),
                old_value: "Draft".to_string(),
                new_value: "Approved".to_string(),
            }],
        ));
        r
    }

    #[test]
    fn summary_view_omits_heavy_fields_and_keeps_light_ones() {
        let reqs = vec![heavy_requirement()];
        let query = RequirementsListQuery {
            view: Some("summary".to_string()),
        };
        let value = requirements_v2_response(&reqs, &query);
        let arr = value.as_array().expect("summary is an array");
        assert_eq!(arr.len(), 1);
        let obj = arr[0].as_object().expect("summary item is an object");

        // The heavy fields must be ABSENT from the summary projection.
        assert!(!obj.contains_key("comments"), "comments must be omitted");
        assert!(!obj.contains_key("history"), "history must be omitted");
        assert!(
            !obj.contains_key("processing_record"),
            "processing_record must be omitted"
        );
        assert!(
            !obj.contains_key("description"),
            "long description must be omitted"
        );

        // The light fields the list/board/dashboard views need must be present.
        assert_eq!(obj.get("spec_id").and_then(|v| v.as_str()), Some("BUG-571"));
        assert!(obj.contains_key("title"));
        assert!(obj.contains_key("status"));
        assert!(obj.contains_key("priority"));
        assert!(obj.contains_key("req_type"));
        assert!(obj.contains_key("feature"));
    }

    #[test]
    fn default_view_returns_the_full_requirement() {
        let reqs = vec![heavy_requirement()];
        let query = RequirementsListQuery::default();
        let value = requirements_v2_response(&reqs, &query);
        let arr = value.as_array().expect("full list is an array");
        let obj = arr[0].as_object().expect("full item is an object");

        // The full view keeps everything, including the heavy nested arrays and
        // the description.
        assert!(obj.contains_key("comments"), "full view keeps comments");
        assert!(obj.contains_key("history"), "full view keeps history");
        assert!(
            obj.contains_key("description"),
            "full view keeps description"
        );
    }

    #[test]
    fn summary_payload_is_much_smaller_than_full() {
        // 50 specs each carrying comments + history (the real-store shape).
        let reqs: Vec<Requirement> = (0..50).map(|_| heavy_requirement()).collect();
        let full = requirements_v2_response(&reqs, &RequirementsListQuery::default());
        let summary = requirements_v2_response(
            &reqs,
            &RequirementsListQuery {
                view: Some("summary".to_string()),
            },
        );
        let full_bytes = serde_json::to_vec(&full).unwrap().len();
        let summary_bytes = serde_json::to_vec(&summary).unwrap().len();
        assert!(
            summary_bytes * 2 < full_bytes,
            "summary ({summary_bytes}) should be far smaller than full ({full_bytes})"
        );
    }
}

/// BUG-1612: every server save goes through `ServerState::save_store`. A save
/// that conflicts with a concurrent on-disk edit returns 409, reloads the
/// in-memory store, and the next save succeeds; auth paths surface the error
/// instead of logging and succeeding.
// trace:BUG-1612 | ai:claude
#[cfg(test)]
mod bug_1612_save_conflict_tests {
    use super::*;
    use crate::web_auth::{WebAuthMode, WebAuthState};
    use aida_core::db::{create_backend, DatabaseBackend};
    use aida_core::RequirementsStore;

    /// A git-backed server over a store holding TASK-1 and user `alice`.
    /// Returns the state, a raw writer on the same store, and TASK-1.
    fn git_server(
        root: &std::path::Path,
    ) -> (
        Arc<ServerState>,
        aida_core::GitBackend,
        aida_core::Requirement,
    ) {
        let store_dir = root.join("store");
        // trace:BUG-2017 | ai:codex — explicit temporary HOME fixture.
        assert!(root
            .canonicalize()
            .unwrap()
            .starts_with(std::env::temp_dir().canonicalize().unwrap()));
        std::fs::create_dir_all(&store_dir).unwrap();
        aida_core::git_ops::init(&store_dir).unwrap();
        let setting = store_dir.join(".git/aida-allocation.toml");
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(setting)
            .unwrap()
            .write_all(b"version=1\nauthoritative=true\n")
            .unwrap();
        let raw = aida_core::GitBackend::new(&store_dir).unwrap();
        let mut seed = RequirementsStore::new();
        seed.add_user(models::User::new(
            "Alice".into(),
            "alice@example.com".into(),
            "alice".into(),
        ));
        raw.save(&seed).unwrap();
        let mut task = aida_core::Requirement::new("Task one".into(), "d".into());
        task.spec_id = Some("TASK-1".into());
        let task = raw.add_requirement(task).unwrap();
        let backend = create_backend(&store_dir, None).unwrap();
        (
            Arc::new(ServerState::new(backend).unwrap()),
            aida_core::GitBackend::new(&store_dir).unwrap(),
            task,
        )
    }

    fn comment(text: &str) -> Json<AddCommentRequest> {
        Json(AddCommentRequest {
            content: text.into(),
            author: Some("tester".into()),
            parent_comment_id: None,
        })
    }

    // A REST edit with no field-history builder (a title change) records a
    // write event authored by the REST convention with no session, never by
    // the operator who launched the server. trace:STORY-1674 | ai:claude
    #[tokio::test]
    async fn rest_write_event_is_authored_aida_rest_without_operator_session() {
        // The server process carries an operator session, so the None
        // assertion below discriminates. aida-core's EnvVarsGuard is
        // crate-private; this restores the variable the same way on drop.
        struct SessionEnv(Option<std::ffi::OsString>);
        impl Drop for SessionEnv {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("AIDA_SESSION_ID", v),
                    None => std::env::remove_var("AIDA_SESSION_ID"),
                }
            }
        }
        let _session = SessionEnv(std::env::var_os("AIDA_SESSION_ID"));
        std::env::set_var("AIDA_SESSION_ID", "operator-session-1674");
        let dir = tempfile::tempdir().unwrap();
        let (state, raw, _task) = git_server(dir.path());
        let body: UpdateRequirementRequest =
            serde_json::from_value(serde_json::json!({ "title": "renamed over REST" })).unwrap();
        let _ = update_requirement_legacy(State(state.clone()), Path("TASK-1".into()), Json(body))
            .await
            .unwrap_or_else(|_| panic!("REST update failed"));
        let on_disk = raw.get_requirement_by_spec_id("TASK-1").unwrap().unwrap();
        assert_eq!(on_disk.title, "renamed over REST");
        let event = on_disk
            .history
            .last()
            .expect("the edit recorded a write event");
        assert!(event.is_write_event());
        assert_eq!(event.author, REST_STATUS_AUTHOR);
        assert_eq!(event.session_id, None);
        assert_eq!(event.harness_version, None);
    }

    #[tokio::test]
    async fn rest_save_conflict_is_409_then_next_save_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let (state, raw, task) = git_server(dir.path());

        // First REST mutation lands.
        let _ = add_comment_legacy(State(state.clone()), Path("TASK-1".into()), comment("one"))
            .await
            .unwrap_or_else(|_| panic!("first comment failed"));

        // Another writer edits TASK-1 on disk; the server's copy is now stale.
        raw.update_spec_atomically(&task, |r| r.title = "edited elsewhere".into())
            .unwrap();

        // The next REST mutation of TASK-1 conflicts: 409, nothing written.
        let Err((code, _)) =
            add_comment_legacy(State(state.clone()), Path("TASK-1".into()), comment("two")).await
        else {
            panic!("a conflicting save must fail");
        };
        assert_eq!(code, StatusCode::CONFLICT);

        // The in-memory store was reloaded, so the retry succeeds and keeps
        // the other writer's edit.
        let _ = add_comment_legacy(State(state.clone()), Path("TASK-1".into()), comment("two"))
            .await
            .unwrap_or_else(|_| panic!("retry after reload failed"));
        let on_disk = raw.get_requirement_by_spec_id("TASK-1").unwrap().unwrap();
        assert_eq!(on_disk.title, "edited elsewhere");
        assert_eq!(on_disk.comments.len(), 2, "both comments persisted");
    }

    #[tokio::test]
    async fn pin_change_surfaces_a_save_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let (state, raw, task) = git_server(dir.path());
        let auth = WebAuthState::for_test(WebAuthMode::Pin);
        let alice = state.store.read().await.users[0].clone();
        let session_user = AuthenticatedUser {
            user_id: alice.id.to_string(),
            handle: "alice".into(),
            name: "Alice".into(),
            project: String::new(),
            role: crate::web_auth::UserRole::Editor,
        };
        let pin_request = || {
            Json(SetPinRequest {
                current_pin: String::new(),
                new_pin: "4321".into(),
            })
        };

        // An in-flight server edit of TASK-1 collides with a concurrent edit.
        state.store.write().await.requirements[0].title = "server edit".into();
        raw.update_spec_atomically(&task, |r| r.title = "edited elsewhere".into())
            .unwrap();

        let result = auth_set_pin_legacy(
            State(state.clone()),
            Extension(auth.clone()),
            Extension(session_user.clone()),
            pin_request(),
        )
        .await;
        let Err((code, _)) = result else {
            panic!("the PIN change must surface the failed save, not succeed");
        };
        assert_eq!(code, StatusCode::CONFLICT);

        // After the reload, the PIN change goes through and persists.
        let ok = auth_set_pin_legacy(
            State(state.clone()),
            Extension(auth),
            Extension(session_user),
            pin_request(),
        )
        .await;
        assert!(matches!(ok, Ok(StatusCode::NO_CONTENT)));
        let persisted = raw.load().unwrap();
        assert!(persisted.users[0].verify_pin("4321"));
        assert_eq!(persisted.requirements[0].title, "edited elsewhere");
    }

    // trace:BUG-1614 | ai:claude — add_comment_legacy previously called
    // Comment::new(body.content, body.author), but Comment::new takes
    // (author, content); content and author were stored swapped.
    #[tokio::test]
    async fn rest_add_comment_stores_content_and_author_without_swap() {
        let dir = tempfile::tempdir().unwrap();
        let (state, raw, _task) = git_server(dir.path());

        let request = Json(AddCommentRequest {
            content: "the requirement needs a design review".into(),
            author: Some("bob".into()),
            parent_comment_id: None,
        });

        let (status, Json(response)) =
            add_comment_legacy(State(state.clone()), Path("TASK-1".into()), request)
                .await
                .unwrap_or_else(|_| panic!("add_comment_legacy failed"));
        assert_eq!(status, StatusCode::CREATED);

        let returned = response.comment.expect("response carries the comment");
        assert_eq!(returned.content, "the requirement needs a design review");
        assert_eq!(returned.author, "bob");

        let on_disk = raw.get_requirement_by_spec_id("TASK-1").unwrap().unwrap();
        assert_eq!(on_disk.comments.len(), 1);
        assert_eq!(
            on_disk.comments[0].content,
            "the requirement needs a design review"
        );
        assert_eq!(on_disk.comments[0].author, "bob");
    }
}

#[cfg(test)]
mod id_config_endpoint_tests {
    // trace:TASK-B6B1278890774EF993D2EBC327862470-149 | ai:claude
    use super::*;
    use aida_core::db::create_backend;
    use aida_core::RequirementsStore;

    /// The REST and gRPC id-config surfaces no longer carry the dead
    /// `digits` knob: GET omits it, a PUT that still sends it is accepted
    /// (the key is ignored), and the gRPC message has no such field.
    #[tokio::test]
    async fn id_config_api_has_no_digits() {
        let dir = tempfile::tempdir().unwrap();
        let backend = create_backend(&dir.path().join("store.yaml"), None).expect("yaml backend");
        backend.save(&RequirementsStore::new()).expect("save store");
        let state = Arc::new(ServerState::new(backend).expect("server state"));

        let Ok(Json(got)) = get_id_config(State(state.clone())).await else {
            panic!("GET id-config errored");
        };
        let json = serde_json::to_value(&got).unwrap();
        assert!(
            json.get("digits").is_none(),
            "GET still exposes digits: {json}"
        );

        let mut body = json.clone();
        body["digits"] = serde_json::json!(9);
        let body: models::IdConfiguration = serde_json::from_value(body).unwrap();
        let Ok(Json(put)) = update_id_config(State(state), Json(body)).await else {
            panic!("PUT id-config with a stray digits key errored");
        };
        let put = serde_json::to_value(&put).unwrap();
        assert!(put.get("digits").is_none(), "PUT echoes digits: {put}");

        let proto = serde_json::to_value(crate::convert::id_config_to_proto(&got)).unwrap();
        assert!(
            proto.get("digits").is_none(),
            "gRPC message has digits: {proto}"
        );
    }
}
