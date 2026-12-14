//! Подсказка следующего сообщения в основном ответе: чтение проверенной проекции и
//! явная подстановка в пустое поле ввода. Только владелец, без кеша, без запроса к модели.

use super::{
    AppState,
    auth::{Correlation, IdempotencyKey, Owner},
    error::{ApiError, ErrorCode},
    extract::{ApiJson, ApiPath, ApiQuery},
};
use crate::{
    idempotency,
    inline_suggestion::{
        self, InlineSuggestionError, InlineSuggestionInserted, InlineSuggestionView,
        InsertSuggestion,
    },
};
use axum::{Json, extract::State};
use serde::Deserialize;
use utoipa::IntoParams;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(project, insert))
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct InlineSuggestionQuery {
    pub block_id: Uuid,
    /// Ревизия блока, которую видел клиент; устаревшая даёт пустую проекцию.
    pub revision: i64,
}

fn map(error: InlineSuggestionError) -> ApiError {
    match error {
        InlineSuggestionError::NotFound => ApiError::new(ErrorCode::NotFound),
        InlineSuggestionError::Invalid => ApiError::new(ErrorCode::InvalidRequest),
        InlineSuggestionError::Unavailable => ApiError::new(ErrorCode::InvalidState),
        InlineSuggestionError::Db(error) => error.into(),
    }
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/inline-suggestion",tag="conversations",params(("id"=Uuid,Path),InlineSuggestionQuery),responses((status=200,description="Проверенная терминальная подсказка закрытого ответа и, только для текущего хода, живая привязка к пустому полю",body=InlineSuggestionView),(status=404,description="Разговор или блок не найден",body=crate::http::error::ErrorEnvelope)))]
async fn project(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(query): ApiQuery<InlineSuggestionQuery>,
) -> Result<Json<InlineSuggestionView>, ApiError> {
    let owner = o.owner_id;
    let result = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            inline_suggestion::project(&mut *conn, owner, id, query.block_id, query.revision)
                .await
                .map_err(map)
        })
    })
    .await?;
    Ok(Json(result))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/inline-suggestion",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=InsertSuggestion,responses((status=200,description="Подсказка стала обычным черновиком: ревизия и та же привязка, текста в ответе нет",body=InlineSuggestionInserted),(status=400,description="Негодная форма или привязка",body=crate::http::error::ErrorEnvelope),(status=404,description="Разговор или блок не найден",body=crate::http::error::ErrorEnvelope),(status=409,description="Предложение устарело, поле занято или согласие изменилось",body=crate::http::error::ErrorEnvelope)))]
async fn insert(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(correlation): Correlation,
    ApiJson(body): ApiJson<InsertSuggestion>,
) -> Result<Json<InlineSuggestionInserted>, ApiError> {
    let owner = o.owner_id;
    let insert = body.clone();
    // Разговор входит в хеш запроса: иначе ответ разговора A повторялся бы по тому же
    // ключу и телу для пути B, не доходя до проверок блока и пустого поля.
    let request = serde_json::json!({"conversation_id": id, "body": &body});
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "insert_inline_suggestion",
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                inline_suggestion::insert_in_tx(conn, owner, id, insert, correlation)
                    .await
                    .map_err(map)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}
