//! Уведомление о приёме команды не заменяет факты CJ и SJ. Даже точное
//! совпадение лишь позволяет продолжить чтение того же потока Control.
use super::{HubGrpc, NativeGoCommandOutcome, Uuid};
use crate::session::{ControlLease, NativeCommandScope};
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

#[derive(sqlx::FromRow)]
struct Issued {
    command_id: Uuid,
    dispatch_attempt: i32,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    control_incarnation: Uuid,
    report_generation: String,
    restore_generation: Uuid,
}

impl Issued {
    fn matches(&self, scope: NativeCommandScope, outcome: &NativeGoCommandOutcome) -> bool {
        self.command_id.to_string() == outcome.command_id
            && u32::try_from(self.dispatch_attempt) == Ok(outcome.dispatch_attempt)
            && self.owner_id == scope.owner
            && self.machine_id == scope.machine
            && self.connection_id == scope.connection
            && self.control_incarnation == scope.incarnation
            && self.report_generation == scope.report_generation.to_string()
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
                i.connection_id,i.control_incarnation,i.report_generation::text,i.restore_generation
           from go_native_transfer_intents i
           join go_native_reservations r using(command_id)
           join commands c on c.id=i.command_id and c.dispatch_attempt=i.dispatch_attempt
           join machine_credentials m on m.machine_id=r.machine_id
          where i.command_id=$1 and r.machine_id=$2 and r.owner_id=$3
            and m.token_sha256=$4 and m.revoked_at is null
            and c.delivery_state='native_reserved' and c.payload->>'native_command' is not null
            and (c.kind in ('go_native_start','go_native_input')
                 or ($5 and c.kind='go_native_compact'))
            and ($5 or r.authority_actor='owner')
            and r.start_anchor=(c.kind='go_native_start')
            and r.target_command_id is null and r.authority_actor is not null",
    )
    .bind(command)
    .bind(machine)
    .bind(owner)
    .bind(credential)
    .bind(cfg!(feature = "testkit"))
    .fetch_optional(&state.pool);
    let Ok(Ok(Some(issued))) =
        tokio::time::timeout(std::time::Duration::from_millis(800), lookup).await
    else {
        return false;
    };
    state
        .registry
        .native_catalog_snapshot(owner, machine, link.connection_id, restore)
        .is_some_and(|snapshot| {
            snapshot.incarnation == lease.key
                && issued.matches(
                    NativeCommandScope {
                        owner,
                        machine,
                        connection: link.connection_id,
                        restore,
                        incarnation: snapshot.incarnation,
                        report_generation: snapshot.report_generation,
                    },
                    outcome,
                )
        })
        && lease.is_current()
}

#[cfg(test)]
mod tests {
    use super::*;
    use canterlot_proto::{
        go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1},
        worker::v1::NativeGoCommandOutcomeKind,
    };

    fn sample() -> (NativeCommandScope, NativeGoCommandOutcome) {
        let scope = NativeCommandScope {
            owner: Uuid::now_v7(),
            machine: Uuid::now_v7(),
            connection: Uuid::now_v7(),
            restore: Uuid::now_v7(),
            incarnation: Uuid::now_v7(),
            report_generation: 1,
        };
        (
            scope,
            NativeGoCommandOutcome {
                connection_id: scope.connection.to_string(),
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
            addressed(enabled, caps, s.connection, s.restore, o)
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
    fn g2_609_native_outcome_matches_only_issued_attempt() {
        let (s, outcome) = sample();
        let issued = Issued {
            command_id: outcome.command_id.parse().unwrap(),
            dispatch_attempt: 1,
            owner_id: s.owner,
            machine_id: s.machine,
            connection_id: s.connection,
            control_incarnation: s.incarnation,
            report_generation: "1".into(),
            restore_generation: s.restore,
        };
        assert!(issued.matches(s, &outcome));
        for change in 0..8 {
            let mut scope = s;
            let mut wrong = outcome.clone();
            match change {
                0 => scope.machine = Uuid::now_v7(),
                1 => scope.owner = Uuid::now_v7(),
                2 => scope.connection = Uuid::now_v7(),
                3 => scope.incarnation = Uuid::now_v7(),
                4 => scope.restore = Uuid::now_v7(),
                5 => scope.report_generation += 1,
                6 => wrong.command_id = Uuid::now_v7().to_string(),
                _ => wrong.dispatch_attempt += 1,
            }
            assert!(!issued.matches(scope, &wrong));
        }
    }
}
