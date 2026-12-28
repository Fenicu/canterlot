//! Предложение и расписание хранят один и тот же набор. Перед срабатыванием
//! из него можно только исключать. После запуска проверяем лишь победителя.
use super::*;
use crate::go_native_approval::{IdentityPins, authority, load_generations_for_update};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Approved {
    version: u8,
    expected_minutes: i64,
    revisions: (i64, i64),
    task: routing::TaskType,
    choices: Vec<Member>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Member {
    index: usize,
    consent: Uuid,
    restore: Uuid,
    generation: i64,
    identity: IdentityPins,
    choice: Choice,
}

impl Member {
    async fn read(
        conn: &mut PgConnection,
        registry: &Registry,
        owner: Uuid,
        target: &ScheduleTarget,
        agent: bool,
        index: usize,
        account: &str,
    ) -> Result<Option<Self>, sqlx::Error> {
        let (choice, pair) =
            match inspect(conn, registry, owner, target, account, agent, Some(index)).await {
                Ok(Some(value)) => value,
                Err(ScheduleError::Db(error)) => return Err(error),
                _ => return Ok(None),
            };
        let Some(grants) = authority::auto_grants(conn, owner, choice.approval).await? else {
            return Ok(None);
        };
        let consent = if agent {
            grants.delegate_auto_grant_id
        } else {
            grants.owner_auto_grant_id
        };
        Ok(consent.map(|consent| Self {
            index,
            consent,
            restore: pair.restore,
            generation: pair.pair_generation,
            identity: pair.pins,
            choice,
        }))
    }

    async fn live(
        &self,
        conn: &mut PgConnection,
        registry: &Registry,
        schedule: &Schedule,
        agent: bool,
    ) -> Result<bool, sqlx::Error> {
        Ok(Self::read(
            conn,
            registry,
            schedule.owner_id,
            &schedule.target,
            agent,
            self.index,
            &self.choice.account,
        )
        .await?
        .as_ref()
            == Some(self))
    }

    fn matches(&self, selected: &auto::Selected) -> bool {
        let b = &selected.binding;
        self.index == selected.pin.candidate_index
            && self.consent == selected.pin.grant
            && self.choice.grant == selected.pin.delegation
            && self.choice.approval.to_string() == b.approval_request_id
            && self.choice.epoch == selected.activation_epoch
            && self.choice.price.to_wire() == b.pricing
            && self.choice.profile == b.profile_name
            && self.choice.account == b.usage_source
            && self.choice.harness == b.harness
            && self.choice.model == b.model
            && self.choice.effort == selected.effort
            && self.generation == b.pair_generation
            && self.restore.to_string() == b.restore_generation
    }
}

impl Approved {
    pub(super) fn choices(&self) -> impl Iterator<Item = &Choice> {
        self.choices.iter().map(|member| &member.choice)
    }

    pub(super) async fn capture(
        conn: &mut PgConnection,
        registry: &Registry,
        owner: Uuid,
        target: &ScheduleTarget,
        agent: bool,
    ) -> Result<Self, ScheduleError> {
        let ScheduleTarget::NewSession {
            machine_id,
            workdir,
            route: Some(route),
            executor: None,
            ..
        } = target
        else {
            return Err(refused());
        };
        let machine = *machine_id;
        if route
            .level
            .as_deref()
            .is_some_and(|level| !routing::LEVELS.contains(&level))
            || !auto::lock_policy(conn, owner, machine).await?
        {
            return Err(refused());
        }
        let (policy, revision) = routing::load_policy(conn, owner).await?;
        let (_, whitelist) = whitelist::view_with_revision(conn, owner).await?;
        let task = policy
            .task_types
            .get(&route.task_type)
            .ok_or_else(refused)?;
        let group = auto::route_group(task, workdir, route.level.as_deref(), None)
            .map_err(|_| refused())?;
        let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
            .fetch_one(&mut *conn)
            .await?;
        let control = registry.connection_id(machine).ok_or_else(refused)?;
        let snapshot = || registry.native_catalog_snapshot(owner, machine, control, restore);
        let catalog = snapshot().ok_or_else(refused)?;
        let mut choices = Vec::new();
        for (index, candidate) in group {
            for entry in &catalog.catalog.entries {
                if entry.harness == candidate.harness
                    && entry.models.iter().any(|m| m.model == candidate.model)
                    && let Some(member) = Member::read(
                        conn,
                        registry,
                        owner,
                        target,
                        agent,
                        index,
                        &entry.usage_source,
                    )
                    .await?
                {
                    choices.push(member);
                }
            }
        }
        if choices.is_empty()
            || !snapshot().is_some_and(|live| {
                live.incarnation == catalog.incarnation
                    && live.report_generation == catalog.report_generation
            })
        {
            return Err(refused());
        }
        choices.sort_by(|a, b| (a.index, &a.choice.profile).cmp(&(b.index, &b.choice.profile)));
        Ok(Self {
            version: 1,
            expected_minutes: task.expected_minutes,
            revisions: (revision, whitelist),
            task: task.clone(),
            choices,
        })
    }

    pub(super) fn matches_target(&self, target: &ScheduleTarget) -> bool {
        self.version == 1
            && !self.choices.is_empty()
            && self
                .choices
                .iter()
                .all(|member| member.choice.matches_target(target))
    }

    async fn same_route(
        &self,
        conn: &mut PgConnection,
        schedule: &Schedule,
    ) -> Result<bool, sqlx::Error> {
        let ScheduleTarget::NewSession {
            route: Some(route), ..
        } = &schedule.target
        else {
            return Ok(false);
        };
        let (policy, revision) = routing::load_policy(conn, schedule.owner_id).await?;
        let (_, list) = whitelist::view_with_revision(conn, schedule.owner_id).await?;
        Ok(self.matches_target(&schedule.target)
            && self.revisions == (revision, list)
            && self.expected_minutes == self.task.expected_minutes
            && policy.task_types.get(&route.task_type) == Some(&self.task))
    }

    pub(super) async fn plan(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        runtime: &NamedRuntime<'_>,
        schedule: &Schedule,
        agent: bool,
    ) -> Result<Plan, GoScheduleError> {
        let owner = schedule.owner_id;
        let first = &self.choices.first().ok_or_else(unavailable)?.choice;
        let machine = first.machine;
        if !runtime.registry.schedule_release.go_native_execution()
            || !auto::lock_policy(tx, owner, machine).await?
            || !self.same_route(tx, schedule).await?
        {
            return Err(unavailable());
        }
        let ctx = go::named_context(tx, runtime, machine).await?;
        let scope = Scope {
            owner,
            machine,
            control: ctx.connection_id,
            restore: ctx.restore_generation,
        };
        let control = ExecutionControl::capture(runtime.registry, scope).ok_or_else(unavailable)?;
        load_generations_for_update(tx, owner, machine).await?;
        let accounts: std::collections::BTreeSet<_> =
            self.choices.iter().map(|m| &m.choice.account).collect();
        for account in accounts {
            crate::go_usage::lock_poll_pair_in_tx(tx, owner, account).await?;
        }
        let mut candidates = Vec::new();
        for member in &self.choices {
            let c = &member.choice;
            if !member.live(tx, runtime.registry, schedule, agent).await?
                || schedules::agent::check_fire(tx, schedule, machine, &c.harness, Some(&c.mode))
                    .await
                    .is_err()
            {
                continue;
            }
            match c.check_rules(tx, runtime.limits, None).await {
                Ok(()) => (),
                Err(GoScheduleError::Window(_)) => continue,
                Err(error) => return Err(error),
            }
            candidates.push(auto::Candidate {
                index: member.index,
                harness: &c.harness,
                effort: Some(&c.effort),
                mode: &c.mode,
                profile: Some(&c.profile),
            });
        }
        if candidates.is_empty() {
            return Err(unavailable());
        }
        let selected = auto::select_in_tx(
            tx,
            runtime.registry,
            auto::Request {
                scope,
                delegate: agent,
                model: &first.model,
                workdir: &first.workdir,
                level: first.level.as_deref(),
                required_effort: None,
                expected_minutes: self.expected_minutes,
                route_revisions: Some(self.revisions),
                candidates: &candidates,
            },
            runtime.limits,
        )
        .await
        .map_err(|_| unavailable())?
        .map_err(|reason| GoScheduleError::Policy(reason.into()))?;
        if selected.control != control
            || runtime
                .registry
                .native_input_data(control.command_scope())
                .is_none()
        {
            return Err(unavailable());
        }
        let winner = self
            .choices
            .iter()
            .find(|m| m.matches(&selected))
            .ok_or_else(unavailable)?;
        Ok(Plan {
            choice: winner.choice.clone(),
            control,
            selected: Some(selected),
        })
    }

    pub(super) async fn current(
        &self,
        conn: &mut PgConnection,
        registry: &Registry,
        schedule: &Schedule,
        pin: &auto::Pin,
        grant: Option<Uuid>,
    ) -> Result<Option<&Choice>, sqlx::Error> {
        if !registry.schedule_release.go_native_execution()
            || !self.same_route(conn, schedule).await?
            || pin.delegation != grant
            || pin.expected_minutes != self.expected_minutes
        {
            return Ok(None);
        }
        let Some(member) = self
            .choices
            .iter()
            .find(|m| m.index == pin.candidate_index && m.consent == pin.grant)
        else {
            return Ok(None);
        };
        Ok(member
            .live(conn, registry, schedule, grant.is_some())
            .await?
            .then_some(&member.choice))
    }
}
