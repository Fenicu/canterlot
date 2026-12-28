//! Редактор показывает сохранённый набор отдельно от результата нового выбора.
//! Наружу выходят только публичные метки и непрозрачная ревизия всего набора.

use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ScheduleAutoOrigin {
    Owner,
    Delegate,
}

#[derive(Serialize, ToSchema)]
struct ScheduleAutoCandidate {
    label: String,
    harness: String,
    model: String,
    effort: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ScheduleAutoPreview {
    origin: ScheduleAutoOrigin,
    /// Сохранённые профили могут уже не иметь действующего допуска.
    saved: Vec<ScheduleAutoCandidate>,
    /// Новый выбор для заданной цели. Лимиты проверяются при запуске.
    candidates: Vec<ScheduleAutoCandidate>,
    /// Для сверки при сохранении. Сама по себе не даёт прав.
    revision: Option<String>,
}

fn profiles(choice: Option<&Json<Saved>>) -> Vec<ScheduleAutoCandidate> {
    let Some(Json(Saved::Auto(set))) = choice else {
        return Vec::new();
    };
    set.choices()
        .map(|c| ScheduleAutoCandidate {
            label: c.account.clone(),
            harness: c.harness.clone(),
            model: c.model.clone(),
            effort: c.effort.clone(),
        })
        .collect()
}

// Включаем и поколения допусков. Повторная выдача с той же меткой меняет ревизию.
fn revision(edit: Option<(Uuid, i64)>, choice: Option<&Json<Saved>>) -> Option<String> {
    let Json(Saved::Auto(set)) = choice? else {
        return None;
    };
    Some(URL_SAFE_NO_PAD.encode(crate::idempotency::request_hash(
        "schedule_native_auto_v1",
        &(edit, set),
    )))
}

pub(crate) fn verify(
    edit: Option<(Uuid, i64)>,
    choice: Option<&Json<Saved>>,
    shown: Option<&str>,
) -> Result<(), ScheduleError> {
    if revision(edit, choice).as_deref() != shown {
        return Err(ScheduleError::Invalid("native_go_choice_changed"));
    }
    Ok(())
}

pub(crate) async fn preview(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    edit: Option<(Uuid, i64)>,
    target: &ScheduleTarget,
) -> Result<ScheduleAutoPreview, ScheduleError> {
    if !registry.schedule_release.go_native_execution() {
        return Err(refused());
    }
    schedules::validate_target(target)?;
    let intent = ScheduleGoIntent::NativeAuto;
    schedules::validate_go_intent_target(conn, owner, target, &intent).await?;
    let (agent, previous) = if let Some((id, base)) = edit {
        let (current, agent, saved): (i64, bool, Option<Json<Saved>>) = sqlx::query_as(
            "select revision,agent_origin,go_native_choice from schedules
             where owner_id=$1 and id=$2 for share",
        )
        .bind(owner)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(ScheduleError::NotFound)?;
        if current != base {
            return Err(ScheduleError::StaleRevision);
        }
        (agent, saved)
    } else {
        (false, None)
    };
    let choice = match select(conn, Some(registry), owner, target, &intent, agent).await {
        Ok(choice) => choice,
        Err(ScheduleError::Invalid("native_go_choice_unavailable")) => None,
        Err(error) => return Err(error),
    };
    Ok(ScheduleAutoPreview {
        origin: if agent {
            ScheduleAutoOrigin::Delegate
        } else {
            ScheduleAutoOrigin::Owner
        },
        saved: profiles(previous.as_ref()),
        candidates: profiles(choice.as_ref()),
        revision: revision(edit, choice.as_ref()),
    })
}
