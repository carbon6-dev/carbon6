//! `/api/v1/docs` (docs/docs.md §9). Every route takes `?realm=` (you;
//! a realm's caller stays in its own), else the caller's realm, else home.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use c6_api as api;
use c6_api::docs::{Doc, DocApplied, DocBatch, DocMarkdownEdit, DocNew, DocPatch, DocQuery, DocRead, DocRestore, DocVersion};
use serde_json::Value;

use crate::HeadState;
use crate::api::ApiResult;
use crate::realms::Caller;

pub fn routes() -> Router<Arc<HeadState>> {
    Router::new()
        .route("/api/v1/docs", get(list).post(create))
        .route("/api/v1/docs/{id}", get(one).patch(patch).delete(remove))
        .route("/api/v1/docs/{id}/ops", post(ops))
        .route("/api/v1/docs/{id}/markdown", post(markdown))
        .route("/api/v1/docs/{id}/read", get(read))
        .route("/api/v1/docs/{id}/history", get(history))
        .route("/api/v1/docs/{id}/restore", post(restore))
        .route("/api/v1/settings/docs", get(get_settings).put(put_settings))
        .route("/api/v1/docs/{id}/export", post(export))
        .route("/api/v1/docs/{id}/exports", get(exports))
        .route("/api/v1/docs/{id}/exports/{export}/file", get(export_file))
        .route("/api/v1/docs/import", post(import))
        .route("/api/v1/docs/{id}/google", get(google).post(to_google))
        .route("/api/v1/docs/{id}/files", post(add_file))
        .route("/api/v1/docs/{id}/files/{blob}", get(file))
        .route("/api/v1/docs/refs", post(refs))
        .route("/api/v1/docs/google/connect", post(google_connect))
        .route("/api/v1/docs/google/accounts", get(google_accounts))
        .route("/api/v1/docs/google/accounts/{account}", axum::routing::delete(google_remove))
        .route("/api/v1/docs/{id}/threads", get(threads).post(new_thread))
        .route("/api/v1/docs/{id}/threads/{thread}/comments", post(reply))
        .route("/api/v1/docs/{id}/threads/{thread}/comments/{comment}", axum::routing::patch(edit_comment).delete(delete_comment))
        .route("/api/v1/docs/{id}/threads/{thread}/resolve", post(resolve))
        .route("/api/v1/docs/{id}/threads/send", post(send_threads))
}

/// The realm's (`?realm=`, through the settings middleware).
async fn get_settings(State(st): State<Arc<HeadState>>) -> ApiResult<Json<api::docs::DocsSettings>> {
    let raw = st.store.setting(super::session::SETTING).await?.unwrap_or_default();
    Ok(Json(serde_json::from_str(&raw).unwrap_or_default()))
}

async fn put_settings(State(st): State<Arc<HeadState>>, Json(s): Json<api::docs::DocsSettings>) -> ApiResult<axum::http::StatusCode> {
    if !matches!(s.write.as_str(), "work" | "realm" | "own") {
        return Err(crate::api::ApiErr(axum::http::StatusCode::BAD_REQUEST, "write is work, realm or own".into()));
    }
    st.store.set_setting(super::session::SETTING, &serde_json::to_string(&s).map_err(anyhow::Error::from)?).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `GET /api/v1/docs/{id}/history`.
#[derive(Clone, Debug, Default, schemars::JsonSchema, serde::Deserialize)]
pub(crate) struct HistoryQuery {
    #[serde(default)]
    pub realm: Option<String>,
    /// Versions at most (newest first; default 200).
    #[serde(default)]
    pub limit: Option<u32>,
}

async fn realm(st: &HeadState, caller: &Caller, r: &api::InRealm) -> anyhow::Result<String> {
    super::realm_for(st, caller, r.realm.as_deref()).await
}

async fn list(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(r): Query<api::InRealm>,
    Query(q): Query<DocQuery>,
) -> ApiResult<Json<Vec<api::docs::DocSummary>>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::list(&st, &realm, &q).await?))
}

/// The new document, and the ids its blocks and `<?c6 block k?>` keys got.
#[derive(serde::Serialize)]
struct Created {
    #[serde(flatten)]
    doc: Doc,
    applied: DocApplied,
}

async fn create(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(r): Query<api::InRealm>,
    Json(n): Json<DocNew>,
) -> ApiResult<Json<Value>> {
    let realm = realm(&st, &caller, &r).await?;
    let (doc, applied) = super::create(&st, &realm, &n, &super::by_of(&caller)).await?;
    Ok(Json(serde_json::to_value(Created { doc, applied }).map_err(anyhow::Error::from)?))
}

async fn one(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<Json<Doc>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::get(&st, &realm, &id).await?))
}

async fn patch(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(p): Json<DocPatch>,
) -> ApiResult<Json<Doc>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::patch(&st, &realm, &id, &p, &super::by_of(&caller)).await?))
}

async fn remove(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<axum::http::StatusCode> {
    let realm = realm(&st, &caller, &r).await?;
    super::delete(&st, &realm, &id, &super::by_of(&caller)).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn ops(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(b): Json<DocBatch>,
) -> ApiResult<Json<DocApplied>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::apply(&st, &realm, &id, &b, &super::by_of(&caller), None).await?))
}

async fn read(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Query(q): Query<DocRead>,
) -> ApiResult<Json<Value>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::read(&st, &realm, &id, &q).await?))
}

async fn markdown(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(edit): Json<DocMarkdownEdit>,
) -> ApiResult<Json<DocApplied>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::edit_markdown(&st, &realm, &id, &edit, &super::by_of(&caller)).await?))
}

async fn history(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult<Json<Vec<DocVersion>>> {
    let realm = super::realm_for(&st, &caller, q.realm.as_deref()).await?;
    Ok(Json(super::history(&st, &realm, &id, q.limit.unwrap_or(200)).await?))
}

async fn restore(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(b): Json<DocRestore>,
) -> ApiResult<Json<DocApplied>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::restore(&st, &realm, &id, &b, &super::by_of(&caller)).await?))
}

async fn export(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(e): Json<api::docs::DocExportIn>,
) -> ApiResult<Json<api::docs::DocExport>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::export::export(&st, &realm, &id, e.format.trim(), &super::by_of(&caller)).await?))
}

async fn exports(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<Json<Vec<api::docs::DocExport>>> {
    let realm = realm(&st, &caller, &r).await?;
    super::get(&st, &realm, &id).await?;
    Ok(Json(super::export::list(&st, &realm, &id).await?))
}

async fn export_file(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, export)): Path<(String, String)>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse;
    let realm = realm(&st, &caller, &r).await?;
    let (name, media, bytes) = super::export::file(&st, &realm, &id, &export).await?;
    let disposition = format!("attachment; filename=\"{}\"", name.replace('"', ""));
    Ok(([(axum::http::header::CONTENT_TYPE, media.to_owned()), (axum::http::header::CONTENT_DISPOSITION, disposition)], bytes)
        .into_response())
}

async fn add_file(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(f): Json<api::docs::DocFileIn>,
) -> ApiResult<Json<api::docs::DocFile>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::files::add(&st, &realm, &id, &f, &super::by_of(&caller)).await?))
}

async fn file(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, blob)): Path<(String, String)>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse;
    let realm = realm(&st, &caller, &r).await?;
    let (name, mime, bytes) = super::files::get(&st, &realm, &id, &blob).await?;
    // Pictures show in the page; anything else downloads. SVG files are
    // downloaded too: the page draws diagrams itself, sanitized.
    let shown = matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp");
    let disposition = format!("{}; filename=\"{}\"", if shown { "inline" } else { "attachment" }, name.replace('"', ""));
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, if shown { mime } else { "application/octet-stream".into() }),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        ],
        bytes,
    )
        .into_response())
}

async fn refs(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(r): Query<api::InRealm>,
    Json(q): Json<api::docs::RefsIn>,
) -> ApiResult<Json<Vec<api::work::LiveAttached>>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::files::refs(&st, &realm, &q.refs).await?))
}

async fn google(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<Json<api::docs::DocGoogle>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::google::of_doc(&st, &realm, &id).await?))
}

async fn to_google(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(g): Json<api::docs::GoogleExportIn>,
) -> ApiResult<Json<api::docs::GoogleFile>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::google::export(&st, &realm, &id, &g, &super::by_of(&caller)).await?))
}

async fn google_connect(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(r): Query<api::InRealm>,
    headers: axum::http::HeaderMap,
    Json(c): Json<api::docs::GoogleConnect>,
) -> ApiResult<Json<Value>> {
    let realm = realm(&st, &caller, &r).await?;
    let origin = crate::api::page_origin(&st, &headers);
    Ok(Json(serde_json::json!({"authorize_url": super::google::connect(&st, &realm, origin.as_deref(), &c.back).await?})))
}

async fn google_accounts(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<Json<Vec<api::OAuthAccount>>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::google::accounts(&st, &realm).await?))
}

async fn google_remove(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(account): Path<String>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<axum::http::StatusCode> {
    let realm = realm(&st, &caller, &r).await?;
    super::google::remove(&st, &realm, &account).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn import(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(r): Query<api::InRealm>,
    Json(i): Json<api::docs::DocImport>,
) -> ApiResult<Json<Value>> {
    let realm = realm(&st, &caller, &r).await?;
    let (doc, applied) = super::export::import(&st, &realm, &i, &super::by_of(&caller)).await?;
    Ok(Json(serde_json::to_value(Created { doc, applied }).map_err(anyhow::Error::from)?))
}

async fn threads(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<Json<Vec<api::docs::DocThread>>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::comments::list(&st, &realm, &id).await?))
}

async fn new_thread(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(n): Json<api::docs::ThreadNew>,
) -> ApiResult<Json<api::docs::DocThread>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::comments::create(&st, &realm, &id, &n, &super::by_of(&caller)).await?))
}

async fn reply(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, thread)): Path<(String, String)>,
    Query(r): Query<api::InRealm>,
    Json(c): Json<api::docs::CommentNew>,
) -> ApiResult<Json<api::docs::DocThread>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::comments::reply(&st, &realm, &id, &thread, &c, &super::by_of(&caller)).await?))
}

async fn edit_comment(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, thread, comment)): Path<(String, String, String)>,
    Query(r): Query<api::InRealm>,
    Json(e): Json<api::docs::CommentEdit>,
) -> ApiResult<Json<api::docs::DocThread>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::comments::edit(&st, &realm, &id, &thread, &comment, &e, &super::by_of(&caller)).await?))
}

async fn delete_comment(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, thread, comment)): Path<(String, String, String)>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<axum::http::StatusCode> {
    let realm = realm(&st, &caller, &r).await?;
    super::comments::delete(&st, &realm, &id, &thread, &comment, &super::by_of(&caller)).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn send_threads(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(r): Query<api::InRealm>,
    Json(s): Json<api::docs::ThreadsSend>,
) -> ApiResult<Json<Vec<api::docs::DocThread>>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::comments::send_many(&st, &realm, &id, &s.threads, &super::by_of(&caller)).await?))
}

async fn resolve(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, thread)): Path<(String, String)>,
    Query(r): Query<api::InRealm>,
) -> ApiResult<Json<api::docs::DocThread>> {
    let realm = realm(&st, &caller, &r).await?;
    Ok(Json(super::comments::resolve(&st, &realm, &id, &thread, &super::by_of(&caller)).await?))
}
