-- Пины назначения фиксируются при первой регистрации под замком пары.
-- Прежняя привязка команды не доказывает активацию и поколение восстановления.
alter table quota_turn_assignments
  add column completion_machine_id uuid,
  add column completion_profile_id uuid,
  add column completion_binding_revision uuid,
  add column completion_account_revision bigint,
  add column completion_activation_epoch uuid,
  add column completion_restore_generation uuid,
  add constraint quota_turn_completion_source_complete check (
    num_nonnulls(completion_machine_id, completion_profile_id, completion_binding_revision,
      completion_account_revision, completion_activation_epoch, completion_restore_generation)
      in (0, 6)
    and (completion_account_revision is null or (completion_account_revision > 0 and billing = 'paid'))
  );

-- Анонимный остаток по источнику. Ревизии в назначении доказывают исходную
-- привязку, а совместимая ротация сохраняет UUID профиля в этой области.
create table go_completed_paid_workload (
  owner_id uuid not null,
  provider text not null,
  account text not null,
  source_machine_id uuid,
  source_profile_id uuid,
  activation_epoch uuid,
  restore_generation uuid,
  synthetic boolean not null default false,
  outstanding_paid bigint not null check (outstanding_paid > 0),
  earliest_seq bigint not null check (earliest_seq > 0),
  post_attempt bigint check (post_attempt > 0),
  post_paid bigint not null default 0 check (post_paid between 0 and outstanding_paid),
  post_earliest_seq bigint check (post_earliest_seq >= earliest_seq),
  check (num_nonnulls(source_machine_id, source_profile_id) in (0, 2)),
  check (num_nonnulls(activation_epoch, restore_generation) in (0, 2)),
  check (activation_epoch is null or source_machine_id is not null),
  check (not synthetic or source_machine_id is null),
  check ((post_paid > 0) = (post_attempt is not null)),
  check ((post_paid > 0) = (post_earliest_seq is not null)),
  foreign key (owner_id, provider, account)
    references go_usage_poll_state (owner_id, provider, account) on delete cascade,
  unique nulls not distinct
    (owner_id, provider, account, source_machine_id, source_profile_id, activation_epoch,
     restore_generation, synthetic)
);

-- Для уцелевших назначений сохраняем доказанные машиной и командой пины.
-- Недостающие позиции и ранние пропуски считаем без разворачивания диапазонов.
with live as (
  select owner_id, provider, account, covered_completion_seq, completion_seq,
         outstanding_attempt, attempt_cutoff
    from go_usage_poll_state
   where completion_seq > covered_completion_seq
), pinned as (
  select p.owner_id, p.provider, p.account, a.completion_seq as seq,
         b.machine_id, b.profile_id, p.outstanding_attempt,
         (a.completion_seq > p.attempt_cutoff) as post_cutoff
    from live p
    join quota_turn_assignments a
      on (a.owner_id, a.subscription, a.account) = (p.owner_id, p.provider, p.account)
    join go_command_bindings b on b.command_id = a.turn_id
    join commands c on c.id = b.command_id and c.machine_id = b.machine_id
    join go_chat_bindings h
      on h.conversation_id = b.conversation_id and h.owner_id = a.owner_id
   where a.billing = 'paid' and a.state = 'completed'
     and a.completion_seq > p.covered_completion_seq and a.completion_seq <= p.completion_seq
     and b.conversation_id = a.conversation_id and c.conversation_id = a.conversation_id
     and c.kind = 'go_input' and b.kind = 'go_input' and b.pricing = 'paid'
     and b.harness = a.harness and b.account = a.account
), bounds as (
  select p.owner_id, p.provider, p.account, p.outstanding_attempt,
         b.post_cutoff, b.low, b.high
    from live p
   cross join lateral (values
     (false, p.covered_completion_seq, coalesce(p.attempt_cutoff, p.completion_seq)),
     (true, p.attempt_cutoff, p.completion_seq)
   ) b(post_cutoff, low, high)
   where b.high > b.low
), numbered as (
  select b.*, p.seq,
         row_number() over (
           partition by b.owner_id, b.provider, b.account, b.post_cutoff order by p.seq
         ) as position
    from bounds b
    left join pinned p on (p.owner_id, p.provider, p.account) = (b.owner_id, b.provider, b.account)
     and p.seq > b.low and p.seq <= b.high
), missing as (
  select owner_id, provider, account, outstanding_attempt, post_cutoff,
         high - low - count(seq) as paid,
         coalesce(min(low + position) filter (where seq - low > position),
                  low + count(seq) + 1) as first_seq
    from numbered
   group by owner_id, provider, account, outstanding_attempt, post_cutoff, low, high
  having count(seq) < high - low
), totals as (
  select owner_id, provider, account, machine_id, profile_id, outstanding_attempt,
         count(*) as paid, min(seq) as first_seq,
         count(*) filter (where post_cutoff) as post_paid,
         min(seq) filter (where post_cutoff) as post_first
    from pinned
   group by owner_id, provider, account, machine_id, profile_id, outstanding_attempt
  union all
  select owner_id, provider, account, null, null, outstanding_attempt,
         sum(paid)::bigint, min(first_seq),
         coalesce(sum(paid) filter (where post_cutoff), 0)::bigint,
         min(first_seq) filter (where post_cutoff)
    from missing
   group by owner_id, provider, account, outstanding_attempt
)
insert into go_completed_paid_workload (
  owner_id, provider, account, source_machine_id, source_profile_id,
  outstanding_paid, earliest_seq, post_attempt, post_paid, post_earliest_seq
)
select owner_id, provider, account, machine_id, profile_id, paid, first_seq,
       case when post_paid > 0 then outstanding_attempt end, post_paid, post_first
  from totals;
