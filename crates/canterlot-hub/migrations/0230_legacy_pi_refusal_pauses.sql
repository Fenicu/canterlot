-- Срок удержания в 1.79 мог быть задержкой повтора, срок эпизода мог
-- измениться позднее, а время события относится к записи журнала хабом.
-- Пауза без доказанного срока должна пережить опрос и смену настроек.
with legacy_reasons as materialized (
  select c.id as conversation_id, c.owner_id, c.machine_id, c.model,
         r.is_hold, r.position, r.reason, pair.*,
         'quota:' || pair.provider ||
           case when pair.account = 'owner' then '' else '@' || pair.account end ||
           ':' || pair.window_kind as reason_key
    from conversations c
    join queue_state q on q.conversation_id = c.id
    cross join lateral (
      select true as is_hold, h.position, h.reason
        from jsonb_array_elements(q.hold_reasons) with ordinality h(reason, position)
       where h.reason->>'reason' = 'quota_exhausted'
      union all
      select false, p.position, p.reason
        from jsonb_array_elements(q.pause_reasons) with ordinality p(reason, position)
       where p.reason->>'reason' = 'limit_reached'
    ) r
    cross join lateral (
      select r.reason->>'provider' as provider, r.reason->>'window' as window_kind,
             coalesce(r.reason->>'account', 'owner') as account
    ) pair
   where c.harness = 'pi' and not q.closed
     and coalesce(r.reason->>'unmetered', 'false') = 'false'
     and r.reason->>'model' is null
     and pair.provider is not null and pair.account ~ '^[a-z0-9-]{1,40}$'
     and pair.window_kind in ('five_hour', 'weekly', 'monthly')
     and not exists (
       select from go_chat_bindings b where b.conversation_id = c.id
     )
     and not exists (
       select from quota_pair_lifecycle l
        where l.owner_id = c.owner_id and l.provider = pair.provider
          and l.account = pair.account and l.mode = 'named'
     )
), pi_reasons as materialized (
  select r.*, refusal.scope, refusal.scope_seq, refusal.execution_id,
         refusal.committed_at, refusal.payload->>'resets_at' as refusal_reset,
         refusal.payload->>'model' as refusal_model
    from legacy_reasons r
    left join lateral (
      select e.scope, e.scope_seq, e.committed_at, e.execution_id, e.payload
        from events e
       where e.scope = 'conversation:' || r.conversation_id::text
         and e.conversation_id = r.conversation_id and e.kind = 'limit_reached'
         and e.payload->>'provider' = r.provider and e.payload->>'window' = r.window_kind
       order by e.scope_seq desc
       limit 1
    ) refusal on true
   where refusal.payload->>'model' is null and (
       r.provider in ('pi', 'kimi')
       or (r.provider = 'opencode' and r.model like 'opencode-go/_%')
       or (r.provider = 'codex' and r.model like 'openai-codex/_%')
       or exists (
         -- У явной привязки имя подписки не обязано совпадать с префиксом модели.
         select from quota_dispatch_assignments d
          where d.owner_id = r.owner_id and d.conversation_id = r.conversation_id
            and d.execution_id = refusal.execution_id and d.machine_id = r.machine_id
            and d.harness = 'pi' and d.target_kind = 'pair'
            and d.subscription = r.provider and d.account = r.account
            and d.created_at <= refusal.committed_at
       )
       or exists (
         select from quota_binding_overrides o
          where o.owner_id = r.owner_id and o.machine_id = r.machine_id and o.harness = 'pi'
            and o.group_kind = 'prefix' and o.provider_group = split_part(r.model, '/', 1)
            and o.target_kind = 'pair' and o.target_subscription = r.provider
            and o.target_account = r.account
       )
       or exists (
         select from quota_wake_rechecks w
         join scheduled_jobs j on j.id = w.job_id
          where w.owner_id = r.owner_id and w.conversation_id = r.conversation_id
            and w.binding_harness = 'pi' and w.binding_machine_id = r.machine_id
            and w.subscription = r.provider and w.account = r.account
            and w.episode_kind = 'quota' and w.window_kind = r.window_kind
            and j.kind = 'wake' and j.payload->>'hold_key' = r.reason_key
            and (j.state = 'pending' or (not r.is_hold and j.state = 'cancelled'))
       )
   )
), pending_wakes as materialized (
  select distinct r.conversation_id, r.reason_key, j.id, j.payload,
         e.job_id is not null and e.hold_generation = coalesce(h.generation, 0)
                              and e.conversation_generation = coalesce(c.hold_generation, 0)
           as current_epoch
    from pi_reasons r
    join scheduled_jobs j on j.conversation_id = r.conversation_id and j.owner_id = r.owner_id
    left join quota_wake_epochs e on e.job_id = j.id and e.owner_id = r.owner_id
                                 and e.conversation_id = r.conversation_id
                                 and e.reason_key = r.reason_key
    left join quota_hold_epochs h on h.owner_id = r.owner_id and h.conversation_id = r.conversation_id
                                 and h.reason_key = r.reason_key
    left join quota_conversation_state c on c.owner_id = r.owner_id
                                        and c.conversation_id = r.conversation_id
   where j.kind = 'wake' and j.state = 'pending'
     and j.payload->>'provider' = r.provider and j.payload->>'window' = r.window_kind
     and coalesce(j.payload->>'account', 'owner') = r.account
     and coalesce(j.payload->>'hold_key', r.reason_key) = r.reason_key
     and coalesce(j.payload->>'unmetered', 'false') = 'false'
     and coalesce(j.payload->>'verified', 'false') = 'false'
), native_evidence as (
  select r.*, d.command_id, d.binding_generation, d.override_revision, d.config_generation,
         coalesce(d.created_at, x.created_at) as turn_bound,
         g.updated_at as binding_changed_at, o.updated_at as override_changed_at
    from pi_reasons r
    join executions x on x.id = r.execution_id and x.conversation_id = r.conversation_id
    join machine_harnesses h on h.machine_id = r.machine_id
                            and h.harness = 'pi' and h.account = r.account
    left join lateral (
      -- Событие не называет команду. Два назначения этого исполнения
      -- не позволяют выбирать удобный рубеж одной из команд.
      select a.*, count(*) over () as matches
        from quota_dispatch_assignments a
       where a.execution_id = x.id and a.conversation_id = r.conversation_id
         and a.created_at <= r.committed_at
       order by a.created_at, a.command_id, a.dispatch_attempt
       limit 1
    ) d on true
    left join quota_binding_generations g on g.owner_id = r.owner_id
      and g.machine_id = r.machine_id and g.harness = 'pi'
      and g.group_kind = 'prefix' and g.provider_group = 'kimi-coding'
    left join quota_binding_overrides o on o.owner_id = r.owner_id
      and o.machine_id = r.machine_id and o.harness = 'pi'
      and o.group_kind = 'prefix' and o.provider_group = 'kimi-coding'
    left join quota_owner_state owner_state on owner_state.owner_id = r.owner_id
   where r.provider in ('pi', 'kimi') and r.model like 'kimi-coding/_%'
     and r.window_kind in ('five_hour', 'monthly')
     and r.refusal_model is null and r.refusal_reset is not null
     and x.created_at < r.committed_at
     and coalesce(d.created_at, x.created_at) > r.committed_at - interval '2100 seconds'
     and (o.revision is null or (o.target_kind = 'pair' and o.target_subscription = 'kimi'
                               and o.target_account = r.account))
     and (
       (d.command_id is null and r.provider = 'pi')
       or (d.matches = 1 and r.provider = 'kimi' and d.owner_id = r.owner_id
           and d.machine_id = r.machine_id and d.harness = 'pi'
           and d.group_kind = 'prefix' and d.provider_group = 'kimi-coding'
           and d.model_evidence = 'confirmed' and d.sent_model = r.model
           and d.target_kind = 'pair' and d.subscription = 'kimi'
           and d.account = r.account and d.physical_account = r.account
           and d.execution_generation = x.generation and d.created_at >= x.created_at
           and d.binding_generation = coalesce(g.generation, 0)
           and d.override_revision is not distinct from o.revision
           and d.config_generation = coalesce(owner_state.config_generation, 0)
           and exists (
             select from commands cmd
              where cmd.id = d.command_id and cmd.conversation_id = r.conversation_id
                and cmd.execution_id = x.id and cmd.execution_generation = x.generation
                and cmd.machine_id = r.machine_id and cmd.kind = 'deliver_input'
                and cmd.dispatch_attempt = d.dispatch_attempt
           ))
     )
     and not exists (
       select from events settings
        where settings.scope = r.scope and settings.scope_seq > r.scope_seq
          and settings.kind = 'conversation_settings_changed'
          and settings.payload #>> '{effective,model}' <> r.model
     )
), timed_reasons as materialized (
  select n.*, reading.resets_at
    from native_evidence n
    cross join lateral (
      -- Сначала восстанавливаем оба окна до выдачи. Показание после
      -- выдачи годится только для проверки непрерывности прежнего срока.
      with before_turn as materialized (
        select distinct on (s.window_kind) s.*
          from limit_snapshots s
         where s.provider = 'kimi' and s.account = n.account
           and s.window_kind in ('five_hour', 'monthly') and s.received_at < n.turn_bound
         order by s.window_kind, s.observed_at desc, s.received_at, s.id
      ), during_turn as materialized (
        select s.*
          from limit_snapshots s
         where s.provider = 'kimi' and s.account = n.account
           and s.window_kind in ('five_hour', 'monthly')
           and s.received_at between n.turn_bound and n.committed_at
      ), history as materialized (
        select * from before_turn
        union all
        select * from during_turn
      ), checkpoints as (
        select n.committed_at as instant
        union
        select received_at from during_turn
        union
        select resets_at from history where resets_at between n.turn_bound and n.committed_at
      ), initial_winner as (
        select s.*
          from before_turn s
         where s.resets_at > n.turn_bound
           and (s.used_permille = 1000 or s.window_kind = n.window_kind)
         order by (s.used_permille = 1000) desc, s.resets_at desc,
                  (s.window_kind = n.window_kind) desc
         limit 1
      )
      select initial.*
        from initial_winner initial
       where not exists (
         -- Проверяем каждый приём показаний и истечение срока. Возврат
         -- к прежнему окну после смены не восстанавливает доказательство.
         select
           from checkpoints p
           left join lateral (
             select recent.window_kind, recent.resets_at
               from (
                 select distinct on (s.window_kind) s.*
                   from history s
                  where s.received_at <= p.instant
                  order by s.window_kind, s.observed_at desc, s.received_at, s.id
               ) recent
              where recent.resets_at > p.instant
                and (recent.used_permille = 1000 or recent.window_kind = n.window_kind)
              order by (recent.used_permille = 1000) desc, recent.resets_at desc,
                       (recent.window_kind = n.window_kind) desc
              limit 1
           ) chosen on true
          where (chosen.window_kind, chosen.resets_at)
                  is distinct from (initial.window_kind, initial.resets_at)
       )
    ) reading
   where reading.window_kind = n.window_kind
     and reading.source = 'poll' and reading.machine_id = n.machine_id
     and reading.execution_id is null and reading.observed_at <= reading.received_at
     and reading.received_at < n.turn_bound
     -- Окно свежести штатного опроса 1.79 должно покрывать и запись отказа.
     and reading.observed_at >= n.committed_at - interval '2100 seconds'
     and (n.binding_changed_at is null or n.binding_changed_at < reading.observed_at)
     and (n.override_changed_at is null or n.override_changed_at < reading.observed_at)
     and to_char(reading.resets_at at time zone 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
           = n.refusal_reset
     and n.refusal_reset = n.reason->>(case when n.is_hold then 'wake_at' else 'resets_at' end)
), episode_evidence as (
  select t.conversation_id, t.is_hold, t.position, e.id as episode_id
    from timed_reasons t
    join quota_episodes e on e.owner_id = t.owner_id and e.subscription = 'kimi'
      and e.account = t.account and e.kind = 'quota' and e.window_kind = t.window_kind
      and e.state = 'active' and e.config_generation = t.config_generation
      -- Последний отказ общего эпизода относится к любому разговору этой пары.
      -- Для таймера ниже проверяется его точная ссылка на уже открытый эпизод.
      and e.resets_at = t.resets_at and e.opened_at <= t.committed_at
), proven_holds as materialized (
  select distinct on (t.conversation_id, t.reason_key)
         t.conversation_id, t.reason_key, t.position, w.id
    from timed_reasons t
    join pending_wakes w on w.conversation_id = t.conversation_id and w.reason_key = t.reason_key
    left join quota_wake_rechecks r on r.job_id = w.id
    left join episode_evidence e on e.conversation_id = t.conversation_id
                                and e.is_hold and e.position = t.position
   where t.is_hold and w.current_epoch and w.payload->>'resets_at' = t.refusal_reset
     and (
       (t.command_id is null and r.job_id is null)
       or (r.owner_id = t.owner_id and r.conversation_id = t.conversation_id
           and r.subscription = 'kimi' and r.account = t.account
           and r.episode_kind = 'quota' and r.window_kind = t.window_kind and r.episode_id = e.episode_id
           and r.binding_machine_id = t.machine_id and r.binding_harness = 'pi'
           and r.binding_group_kind = 'prefix' and r.binding_provider_group = 'kimi-coding'
           and r.binding_physical_account = t.account and r.binding_generation = t.binding_generation
           and r.override_revision is not distinct from t.override_revision
           and r.config_generation = t.config_generation)
     )
   order by t.conversation_id, t.reason_key, w.id
), unproven as materialized (
  select r.*
    from pi_reasons r
   where not exists (
     select from proven_holds h
      where h.conversation_id = r.conversation_id and r.is_hold and h.position = r.position
   )
     and not exists (
       select from timed_reasons t
       left join episode_evidence e on e.conversation_id = t.conversation_id
                                   and not e.is_hold and e.position = t.position
        where t.conversation_id = r.conversation_id and not t.is_hold
          and not r.is_hold and t.position = r.position
          and (t.command_id is null or e.episode_id is not null)
     )
), manual_windows as (
  select distinct conversation_id, window_kind from unproven
), affected as (
  select distinct owner_id, conversation_id from unproven
), retired_reasons as (
  select distinct owner_id, conversation_id, reason_key from unproven u
   where not exists (
     -- У паузы и доказанного удержания может быть общий ключ.
     select from pi_reasons h
      where h.conversation_id = u.conversation_id and h.reason_key = u.reason_key
        and h.is_hold
        and not exists (
          select from unproven removed
           where removed.conversation_id = h.conversation_id
             and removed.is_hold and removed.position = h.position
        )
   )
), markers as (
  insert into go_pi_manual_pauses (conversation_id, account, window_kind, model)
  select conversation_id, 'owner', window_kind, '' from manual_windows
  on conflict do nothing
), retired as (
  update scheduled_jobs j
     set state = 'cancelled', updated_at = clock_timestamp(),
         result = case when r.reason_key is null then '{"reason":"stale_epoch"}'::jsonb
                       else '{"reason":"legacy_pi_manual_refusal"}'::jsonb end
    from pending_wakes w
    left join retired_reasons r using (conversation_id, reason_key)
    left join proven_holds p using (conversation_id, reason_key)
   where j.id = w.id and j.state = 'pending'
     and (r.reason_key is not null or (p.id is not null and p.id <> w.id))
), epochs as (
  insert into quota_hold_epochs (owner_id, conversation_id, reason_key, generation)
  select owner_id, conversation_id, reason_key, 1 from retired_reasons
  on conflict (conversation_id, reason_key) do update
      set generation = quota_hold_epochs.generation + 1, updated_at = clock_timestamp()
), intents as (
  update conversations c
     set resume_pending = false, resume_pending_until = null,
         resume_intent_generation = resume_intent_generation + 1
    from affected a
   where c.id = a.conversation_id and c.owner_id = a.owner_id
)
-- Формат паузы совпадает с обычной записью PauseReason::LimitReached.
-- Остальные причины остаются на месте, включая недельный резерв.
update queue_state q
   set hold_reasons = coalesce((
         select jsonb_agg(h.reason order by h.position)
           from jsonb_array_elements(q.hold_reasons) with ordinality h(reason, position)
          where not exists (
            select from unproven u where u.conversation_id = q.conversation_id
              and u.is_hold and u.position = h.position
          )
       ), '[]'::jsonb),
       pause_reasons = coalesce((
         select jsonb_agg(p.reason order by p.position)
           from jsonb_array_elements(q.pause_reasons) with ordinality p(reason, position)
          where not exists (
            select from unproven u where u.conversation_id = q.conversation_id
              and not u.is_hold and u.position = p.position
          )
       ), '[]'::jsonb) || (
         select jsonb_agg(jsonb_build_object(
                    'reason', 'limit_reached', 'provider', 'pi', 'window', w.window_kind
                  ) order by w.window_kind)
           from manual_windows w where w.conversation_id = q.conversation_id
       )
  from affected a
 where q.conversation_id = a.conversation_id;
