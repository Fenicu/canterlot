//! Согласие владельца на подсказки следующего сообщения для Pi, Codex и OpenCode.
//!
//! Только запись согласия по харнессу: ни одна операция здесь не разрешает запрос к модели и
//! не включает подсказки. Старая настройка Claude Code остаётся отдельной и этими маршрутами
//! не читается и не меняется.

use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::{ApiError, ErrorCode},
    extract::{ApiJson, ApiPath},
};
use crate::{
    idempotency,
    suggestion_consent::{
        self, Consent, ConsentError, Harness, PutConsent, SUPPORTED_NOTICE_VERSION,
    },
};
use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(read, replace))
}

/// Харнесс из пути: только `pi`, `codex` и `opencode`, без псевдонимов и Claude Code.
fn parse_harness(value: &str) -> Result<Harness, ApiError> {
    value
        .parse()
        .map_err(|_| ApiError::new(ErrorCode::InvalidRequest))
}

/// Ответ несёт только явные метаданные согласия: ни текста, ни данных владельца.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct SuggestionConsentView {
    /// `pi`, `codex` или `opencode`.
    pub harness: String,
    pub enabled: bool,
    /// 0 — строки ещё нет.
    pub revision: i64,
    /// Принятая версия предупреждения; `null`, пока подсказки ни разу не включали.
    pub notice_version: Option<i32>,
    /// Действующая версия предупреждения, которую принимают перед включением.
    pub required_notice_version: i32,
}

impl SuggestionConsentView {
    fn new(harness: Harness, consent: Consent) -> Self {
        Self {
            harness: harness.as_str().to_owned(),
            enabled: consent.enabled,
            revision: consent.revision,
            notice_version: consent.notice_version,
            required_notice_version: SUPPORTED_NOTICE_VERSION,
        }
    }
}

/// Закрытая форма изменения: неизвестные поля и приведение типов отклоняются.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SuggestionConsentBody {
    pub enabled: bool,
    /// Ревизия, которую видел владелец; 0 — строки ещё нет.
    pub expected_revision: i64,
    /// Подтверждение предупреждения о цене и полном контексте; обязательно при включении.
    pub notice_version: Option<i32>,
}

/// Хеш повтора по запросу целиком: харнесс из пути входит вместе с телом, поэтому тот же
/// ключ на другом харнессе даёт конфликт, а не чужой сохранённый ответ.
#[derive(Serialize)]
struct HashedRequest<'a> {
    harness: &'a str,
    enabled: bool,
    expected_revision: i64,
    notice_version: Option<i32>,
}

/// Отказ записи без значений владельца: устаревшая ревизия — конфликт версии, а
/// негодная форма и переполнение ревизии — не 500.
fn consent_error(error: ConsentError) -> ApiError {
    match error {
        ConsentError::Stale | ConsentError::RevisionOverflow => {
            ApiError::new(ErrorCode::VersionConflict)
        }
        ConsentError::InvalidExpectedRevision
        | ConsentError::NoticeRequired
        | ConsentError::UnknownNoticeVersion => ApiError::new(ErrorCode::InvalidRequest),
        ConsentError::Db(error) => error.into(),
    }
}

#[utoipa::path(get,path="/api/v1/suggestion-consent/{harness}",tag="conversations",params(("harness"=String,Path)),responses((status=200,description="Согласие владельца на подсказки для харнесса; строки нет — выключено с ревизией 0",body=SuggestionConsentView)))]
async fn read(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(harness): ApiPath<String>,
) -> Result<Json<SuggestionConsentView>, ApiError> {
    let harness = parse_harness(&harness)?;
    let consent =
        suggestion_consent::read(&mut *s.pool.acquire().await?, o.owner_id, harness).await?;
    Ok(Json(SuggestionConsentView::new(harness, consent)))
}

#[utoipa::path(put,path="/api/v1/suggestion-consent/{harness}",tag="conversations",params(("harness"=String,Path),("Idempotency-Key"=String,Header)),request_body=SuggestionConsentBody,responses((status=200,description="Согласие сохранено; запрос к модели этим не разрешается",body=SuggestionConsentView)))]
async fn replace(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(harness): ApiPath<String>,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(b): ApiJson<SuggestionConsentBody>,
) -> Result<Json<SuggestionConsentView>, ApiError> {
    let harness = parse_harness(&harness)?;
    let owner = o.owner_id;
    let request = HashedRequest {
        harness: harness.as_str(),
        enabled: b.enabled,
        expected_revision: b.expected_revision,
        notice_version: b.notice_version,
    };
    let put = PutConsent {
        enabled: b.enabled,
        expected_revision: b.expected_revision,
        notice_version: b.notice_version,
    };
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_suggestion_consent",
        &request,
        None,
        move |conn| {
            Box::pin(async move {
                let consent = suggestion_consent::put_in_tx(conn, owner, harness, put)
                    .await
                    .map_err(consent_error)?;
                Ok::<_, ApiError>(SuggestionConsentView::new(harness, consent))
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}
