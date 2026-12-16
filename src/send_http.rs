//! Local desktop-only review for pending send requests. It never delivers.
use crate::{
    events::EventStore,
    plugins::{AccountScope, Permission, Plugin, PluginKind},
    send_requests::{self, Decision, Error as SendError},
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Extension, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Semaphore;

pub(crate) const PATH: &str = "/api/v1/send-requests";
pub(crate) const INSPECT: &str = "/api/v1/send-requests/inspect";
pub(crate) const DECIDE: &str = "/api/v1/send-requests/decide";
const MAX_BODY: usize = 8 * 1024;

#[derive(Clone)]
struct Host {
    archive: EventStore,
    permits: Arc<Semaphore>,
}

pub(crate) fn router(archive: EventStore) -> Router {
    Router::new()
        .route(PATH, axum::routing::get(list))
        .route(
            INSPECT,
            post(inspect).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
        .route(
            DECIDE,
            post(decide).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
        .with_state(Host {
            archive,
            permits: Arc::new(Semaphore::new(4)),
        })
}

pub(crate) fn write_route(path: &str) -> bool {
    matches!(path, INSPECT | DECIDE)
}

#[derive(Debug)]
struct Api(StatusCode, &'static str);

impl IntoResponse for Api {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":{"code":self.1}}))).into_response()
    }
}

impl From<SendError> for Api {
    fn from(error: SendError) -> Self {
        use SendError::*;
        match error {
            Input => Self(StatusCode::BAD_REQUEST, "bad_send_request"),
            Conflict => Self(StatusCode::CONFLICT, "send_request_id_conflict"),
            Missing => Self(StatusCode::NOT_FOUND, "not_found"),
            Stale => Self(StatusCode::CONFLICT, "send_request_stale"),
            Quota => Self(StatusCode::TOO_MANY_REQUESTS, "send_request_quota_full"),
            Disabled => Self(StatusCode::CONFLICT, "send_requests_not_initialized"),
            Storage => Self(StatusCode::SERVICE_UNAVAILABLE, "send_store_unavailable"),
        }
    }
}

fn scope(plugin: &Plugin) -> Result<AccountScope, Api> {
    plugin
        .account_scope
        .as_ref()
        .filter(|_| {
            plugin.kind == PluginKind::Desktop
                && plugin.permissions.contains(&Permission::SendReview)
                && matches!(plugin.account_scope.as_ref().unwrap().platform.as_str(), "wechat" | "qq" | "wecom")
        })
        .cloned()
        .ok_or(Api(StatusCode::FORBIDDEN, "permission_required"))
}

async fn work<T: serde::Serialize + Send + 'static>(
    host: Host,
    operation: impl FnOnce(&EventStore) -> Result<T, SendError> + Send + 'static,
) -> Result<Json<T>, Api> {
    let permit = host
        .permits
        .try_acquire_owned()
        .map_err(|_| Api(StatusCode::SERVICE_UNAVAILABLE, "send_store_busy"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation(&host.archive)
    })
    .await
    .map_err(|_| Api(StatusCode::SERVICE_UNAVAILABLE, "send_store_unavailable"))?
    .map(Json)
    .map_err(Api::from)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    status: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn list(
    State(host): State<Host>,
    Extension(plugin): Extension<Plugin>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, Api> {
    let scope = scope(&plugin)?;
    let Query(query) = query.map_err(|_| Api(StatusCode::BAD_REQUEST, "bad_send_request"))?;
    let limit = query.limit.unwrap_or(20);
    let offset = query.offset.unwrap_or(0);
    let items = work(host, move |archive| {
        send_requests::list_for_review(
            archive,
            &scope,
            query.status.as_deref(),
            limit,
            offset,
        )
    })
    .await?
    .0;
    Ok(Json(json!({"items":items,"limit":limit,"offset":offset})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectBody {
    request_id: String,
}

async fn inspect(
    State(host): State<Host>,
    Extension(plugin): Extension<Plugin>,
    body: Result<Json<InspectBody>, JsonRejection>,
) -> Result<Json<send_requests::Inspection>, Api> {
    let scope = scope(&plugin)?;
    let Json(request) = body.map_err(|err| match err.status() {
        StatusCode::PAYLOAD_TOO_LARGE => Api(StatusCode::PAYLOAD_TOO_LARGE, "send_body_too_large"),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => Api(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json_required"),
        _ => Api(StatusCode::BAD_REQUEST, "bad_send_request"),
    })?;
    let reviewer = plugin.id;
    work(host, move |archive| {
        send_requests::inspect(archive, &reviewer, &scope, &request.request_id)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideBody {
    request_id: String,
    challenge: String,
    decision: Decision,
}

async fn decide(
    State(host): State<Host>,
    Extension(plugin): Extension<Plugin>,
    body: Result<Json<DecideBody>, JsonRejection>,
) -> Result<Json<send_requests::Status>, Api> {
    let scope = scope(&plugin)?;
    let Json(request) = body.map_err(|err| match err.status() {
        StatusCode::PAYLOAD_TOO_LARGE => Api(StatusCode::PAYLOAD_TOO_LARGE, "send_body_too_large"),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => Api(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json_required"),
        _ => Api(StatusCode::BAD_REQUEST, "bad_send_request"),
    })?;
    let reviewer = plugin.id;
    work(host, move |archive| {
        send_requests::decide(
            archive,
            &reviewer,
            &scope,
            &request.request_id,
            &request.challenge,
            request.decision,
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::PluginKind;
    use crate::send_requests::{ConversationType, Prepare};
    use axum::{
        Extension,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use std::collections::BTreeSet;
    use tower::ServiceExt;

    fn plugin(kind: PluginKind, permission: Permission, scope: Option<AccountScope>) -> Plugin {
        Plugin {
            id: "local.desktop".into(),
            kind,
            permissions: BTreeSet::from([permission]),
            account_scope: scope,
            campus_profile: None,
        }
    }

    #[test]
    fn human_review_requires_desktop_send_review_exact_scope() {
        let account = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
        };
        assert!(scope(&plugin(
            PluginKind::Desktop,
            Permission::SendReview,
            Some(account.clone())
        ))
        .is_ok());
        assert!(scope(&plugin(
            PluginKind::Tool,
            Permission::SendReview,
            None
        ))
        .is_err());
        assert!(scope(&plugin(
            PluginKind::Desktop,
            Permission::SendPrepare,
            Some(account)
        ))
        .is_err());
    }

    #[tokio::test]
    async fn inspect_and_decide_are_explicit_and_duplicate_approval_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let archive = EventStore::init(dir.path()).unwrap();
        let scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
        };
        send_requests::prepare(
            &archive,
            "local.http-bridge",
            None,
            Prepare {
                platform: "wechat".into(),
                account_id: "wxid_fixture".into(),
                conversation_type: ConversationType::Private,
                conversation_id: "wxid_peer".into(),
                text: "hello".into(),
                request_id: "request_0001".into(),
            },
        )
        .unwrap();
        let desktop = Plugin {
            id: "local.desktop".into(),
            kind: PluginKind::Desktop,
            permissions: BTreeSet::from([Permission::SendReview]),
            account_scope: Some(scope),
            campus_profile: None,
        };
        let app = router(archive).layer(Extension(desktop));
        let request = |path: &str, body: serde_json::Value| {
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let response = app
            .clone()
            .oneshot(request(INSPECT, json!({"request_id":"request_0001"})))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let inspection: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(inspection["body"], "hello");
        assert_eq!(inspection["external_action_performed"], false);
        let challenge = inspection["challenge"].as_str().unwrap().to_owned();
        let decide = |challenge: &str, extra: bool| {
            let mut value = json!({
                "request_id":"request_0001","challenge":challenge,"decision":"approve"
            });
            if extra {
                value["unexpected"] = json!(true);
            }
            request(DECIDE, value)
        };
        let approved = app
            .clone()
            .oneshot(decide(&challenge, false))
            .await
            .unwrap();
        assert_eq!(approved.status(), StatusCode::OK);
        let body = to_bytes(approved.into_body(), 64 * 1024).await.unwrap();
        let approved: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(approved["state"], "approved");
        assert_eq!(approved["delivery_performed"], false);
        assert_eq!(approved["duplicate"], false);
        let duplicate = app
            .clone()
            .oneshot(decide(&challenge, false))
            .await
            .unwrap();
        let body = to_bytes(duplicate.into_body(), 64 * 1024).await.unwrap();
        let duplicate: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(duplicate["duplicate"], true);
        assert_eq!(duplicate["audit"].as_array().unwrap().len(), 3);
        let invalid = app.oneshot(decide(&challenge, true)).await.unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }
}
