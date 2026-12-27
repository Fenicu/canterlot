//! Уведомление о приёме команды не заменяет факты CJ и SJ. Даже точное
//! совпадение лишь позволяет продолжить чтение того же потока Control.
use super::{HubGrpc, NativeGoCommandOutcome, Uuid};
use crate::{go_native_approval::Scope, session::ControlLease};
use canterlot_proto::go_native_execution::{
    offers_data_incarnation, valid_native_go_command_outcome,
};

fn addressed(
    enabled: bool,
    capabilities: &[String],
    connection: Uuid,
    restore: Uuid,
    outcome: &NativeGoCommandOutcome,
) -> bool {
    enabled
        && offers_data_incarnation(capabilities)
        && valid_native_go_command_outcome(outcome)
        && outcome.connection_id == connection.to_string()
        && outcome.restore_generation == restore.to_string()
}

fn receipt_allowed(kind: &str, actor: &str, testkit: bool) -> bool {
    match kind {
        "go_native_start" | "go_native_input" => testkit || matches!(actor, "owner" | "delegate"),
        "go_native_compact" => testkit || actor == "owner",
        _ => false,
    }
}

#[derive(sqlx::FromRow)]
struct Issued {
    kind: String,
    authority_actor: String,
    command_id: Uuid,
    dispatch_attempt: i32,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    control_incarnation: Uuid,
    restore_generation: Uuid,
}

impl Issued {
    fn matches(&self, scope: Scope, incarnation: Uuid, outcome: &NativeGoCommandOutcome) -> bool {
        self.command_id.to_string() == outcome.command_id
            && u32::try_from(self.dispatch_attempt) == Ok(outcome.dispatch_attempt)
            && self.owner_id == scope.owner
            && self.machine_id == scope.machine
            && self.connection_id == scope.control
            && self.control_incarnation == incarnation
            && self.restore_generation == scope.restore
    }
}

pub(super) async fn matches(
    state: &HubGrpc,
    lease: &ControlLease,
    owner: Uuid,
    credential: &[u8],
    outcome: &NativeGoCommandOutcome,
) -> bool {
    let machine = lease.machine_id;
    let link = lease.report_link();
    let restore = state.installation.restore_generation;
    let Some(caps) = state.registry.capabilities_for_report(machine, link) else {
        return false;
    };
    if !addressed(
        state.go_native_execution,
        &caps,
        link.connection_id,
        restore,
        outcome,
    ) {
        return false;
    }
    let Ok(command) = outcome.command_id.parse::<Uuid>() else {
        return false;
    };
    // Команда, резерв и намерение неизменяемы. Читаем их одним снимком,
    // не берём замки очереди и не ждём БД дольше бюджета Control.
    let lookup = sqlx::query_as::<_, Issued>(
        "select i.command_id,i.dispatch_attempt,r.owner_id,r.machine_id,
                i.connection_id,i.control_incarnation,i.restore_generation,c.kind,r.authority_actor
           from go_native_transfer_intents i
           join go_native_reservations r using(command_id)
           join commands c on c.id=i.command_id and c.dispatch_attempt=i.dispatch_attempt
                          and c.machine_id=r.machine_id
           join machine_credentials m on m.machine_id=r.machine_id
          where i.command_id=$1 and r.machine_id=$2 and r.owner_id=$3
            and m.token_sha256=$4 and m.revoked_at is null
            and c.delivery_state='native_reserved' and c.payload->>'native_command' is not null
            and c.kind in ('go_native_start','go_native_input','go_native_compact')
            and r.start_anchor=(c.kind='go_native_start')
            and r.target_command_id is null and r.authority_actor is not null",
    )
    .bind(command)
    .bind(machine)
    .bind(owner)
    .bind(credential)
    .fetch_optional(&state.pool);
    let Ok(Ok(Some(issued))) =
        tokio::time::timeout(std::time::Duration::from_millis(800), lookup).await
    else {
        return false;
    };
    // Квитанция называет попытку, но не поколение отчёта. Оно ограничивает
    // выдачу кадра, а после выдачи даже синхронизация нового отчёта допустима.
    let scope = Scope {
        owner,
        machine,
        control: link.connection_id,
        restore,
    };
    issued.matches(scope, lease.key, outcome)
        && receipt_allowed(
            &issued.kind,
            &issued.authority_actor,
            cfg!(feature = "testkit"),
        )
        && state
            .registry
            .control_credential_for_incarnation(machine, scope.control, lease.key)
            .as_deref()
            == Some(credential)
        && lease.is_current()
}

#[cfg(test)]
mod tests {
    use super::*;
    use canterlot_proto::{
        go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1},
        worker::v1::NativeGoCommandOutcomeKind,
    };

    fn sample() -> (Scope, NativeGoCommandOutcome) {
        let scope = Scope {
            owner: Uuid::now_v7(),
            machine: Uuid::now_v7(),
            control: Uuid::now_v7(),
            restore: Uuid::now_v7(),
        };
        (
            scope,
            NativeGoCommandOutcome {
                connection_id: scope.control.to_string(),
                restore_generation: scope.restore.to_string(),
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                kind: NativeGoCommandOutcomeKind::Admitted as i32,
                reason: String::new(),
            },
        )
    }

    #[test]
    fn g2_609_native_outcome_requires_scope_and_negotiation() {
        let (s, outcome) = sample();
        let caps = [
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_DATA_INCARNATION_V1,
        ]
        .map(str::to_owned);
        let check = |enabled, caps: &[String], o: &NativeGoCommandOutcome| {
            addressed(enabled, caps, s.control, s.restore, o)
        };
        assert!(check(true, &caps, &outcome));
        assert!(!check(false, &caps, &outcome));
        assert!(!check(true, &caps[1..], &outcome));
        assert!(!check(true, &caps[..1], &outcome));
        for change in 0..6 {
            let mut wrong = outcome.clone();
            match change {
                0 => wrong.connection_id = Uuid::now_v7().to_string(),
                1 => wrong.restore_generation = Uuid::now_v7().to_string(),
                2 => wrong.command_id.clear(),
                3 => wrong.dispatch_attempt = 0,
                4 => wrong.reason = "unexpected".into(),
                _ => wrong.kind = -1,
            }
            assert!(!check(true, &caps, &wrong));
        }
    }

    #[test]
    fn native_outcome_ordinary_authority_for_owner_and_delegate() {
        assert!(receipt_allowed("go_native_compact", "owner", false));
        assert!(!receipt_allowed("go_native_compact", "delegate", false));
        for kind in ["go_native_start", "go_native_input"] {
            assert!(receipt_allowed(kind, "delegate", false));
            assert!(receipt_allowed(kind, "owner", false));
        }
        assert!(!receipt_allowed("go_native_steer", "owner", false));
        assert!(!receipt_allowed("go_native_steer", "delegate", false));
        assert!(receipt_allowed("go_native_compact", "delegate", true));
        assert!(!receipt_allowed("go_native_steer", "delegate", true));
    }

    #[test]
    fn g2_609_native_outcome_matches_only_issued_attempt() {
        let (s, outcome) = sample();
        let incarnation = Uuid::now_v7();
        let issued = Issued {
            kind: "go_native_start".into(),
            authority_actor: "owner".into(),
            command_id: outcome.command_id.parse().unwrap(),
            dispatch_attempt: 1,
            owner_id: s.owner,
            machine_id: s.machine,
            connection_id: s.control,
            control_incarnation: incarnation,
            restore_generation: s.restore,
        };
        assert!(issued.matches(s, incarnation, &outcome));
        for change in 0..7 {
            let mut key = incarnation;
            let mut scope = s;
            let mut wrong = outcome.clone();
            match change {
                0 => scope.machine = Uuid::now_v7(),
                1 => scope.owner = Uuid::now_v7(),
                2 => scope.control = Uuid::now_v7(),
                3 => key = Uuid::now_v7(),
                4 => scope.restore = Uuid::now_v7(),
                5 => wrong.command_id = Uuid::now_v7().to_string(),
                _ => wrong.dispatch_attempt += 1,
            }
            assert!(!issued.matches(scope, key, &wrong));
        }
    }
}
