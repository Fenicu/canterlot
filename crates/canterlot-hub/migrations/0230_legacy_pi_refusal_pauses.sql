-- В 1.79 срок удержания и время запуска задания могли быть рассчитаны
-- по задержке повтора. Срок эпизода мог измениться после отказа.
-- Свидетельство для старой Kimi — срок в самом отказе и показание
-- той же машины, уже принятое к моменту отказа при прежней привязке.
with pi_reasons as materialized (
  select c.id as conversation_id, c.owner_id, c.machine_id, c.harness, c.model,
         r.is_hold, r.position, r.reason,
         r.reason->>'provider' as provider, r.reason->>'window' as window_kind,
         'quota:' || (r.reason->>'provider') || ':' || (r.reason->>'window') as reason_key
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
   where c.harness = 'pi' and not q.closed
     and coalesce(r.reason->>'account', 'owner') = 'owner'
     and coalesce(r.reason->>'unmetered', 'false') = 'false'
     and r.reason->>'model' is null
     and r.reason->>'window' in ('five_hour', 'weekly', 'monthly')
     and (r.reason->>'provider' in ('pi', 'kimi')
       or (r.reason->>'provider' = 'opencode' and c.model like 'opencode-go/_%')
       or (r.reason->>'provider' = 'codex' and c.model like 'openai-codex/_%'))
     and not exists (
       select from go_chat_bindings b where b.conversation_id = c.id
     )
     and not exists (
       select from quota_pair_lifecycle l
        where l.owner_id = c.owner_id and l.provider = r.reason->>'provider'
          and l.account = 'owner' and l.mode = 'named'
     )
), pending_wakes as materialized (
  select distinct r.conversation_id, r.reason_key, j.id, j.payload
    from pi_reasons r
    join scheduled_jobs j on j.conversation_id = r.conversation_id and j.owner_id = r.owner_id
   where j.kind = 'wake' and j.state = 'pending'
     and j.payload->>'provider' = r.provider
     and j.payload->>'window' = r.window_kind
     and coalesce(j.payload->>'account', 'owner') = 'owner'
     and coalesce(j.payload->>'hold_key', r.reason_key) = r.reason_key
     and coalesce(j.payload->>'unmetered', 'false') = 'false'
     and coalesce(j.payload->>'verified', 'false') = 'false'
), unproven as materialized (
  select r.*
    from pi_reasons r
    left join lateral (
      select e.scope, e.scope_seq, e.committed_at, e.payload
        from events e
       where e.scope = 'conversation:' || r.conversation_id::text
         and e.conversation_id = r.conversation_id and e.kind = 'limit_reached'
         and e.payload->>'provider' = r.provider and e.payload->>'window' = r.window_kind
       order by e.scope_seq desc
       limit 1
    ) refusal on true
   where not exists (
     select
       from (
         select distinct on (s.window_kind) s.*
           from limit_snapshots s
          where s.provider = 'kimi' and s.account = 'owner'
            and s.window_kind in ('five_hour', 'monthly')
            and s.observed_at <= s.received_at and s.received_at <= refusal.committed_at
          order by s.window_kind, s.observed_at desc, s.received_at desc, s.id desc
       ) reading
       join machine_harnesses h on h.machine_id = r.machine_id
                              and h.harness = r.harness and h.account = 'owner'
      where r.provider in ('pi', 'kimi') and r.model like 'kimi-coding/_%'
        and r.window_kind in ('five_hour', 'monthly')
        and refusal.payload->>'model' is null
        and reading.source = 'poll' and reading.machine_id = r.machine_id
        and reading.execution_id is null
        and (reading.window_kind = r.window_kind or reading.used_permille = 1000)
        and reading.resets_at > refusal.committed_at
        and to_char(reading.resets_at at time zone 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
              = refusal.payload->>'resets_at'
        and not exists (
          select from quota_binding_generations g
           where g.owner_id = r.owner_id and g.machine_id = r.machine_id and g.harness = r.harness
             and g.group_kind = 'prefix' and g.provider_group = 'kimi-coding'
             and g.updated_at >= reading.observed_at
        )
        and not exists (
          select from events settings
           where settings.scope = refusal.scope and settings.scope_seq > refusal.scope_seq
             and settings.kind = 'conversation_settings_changed'
             and settings.payload #>> '{effective,model}' <> r.model
        )
        and (
          (not r.is_hold and r.reason->>'resets_at' = refusal.payload->>'resets_at')
          or (r.is_hold and r.reason->>'wake_at' = refusal.payload->>'resets_at' and exists (
            select from pending_wakes j
             where j.conversation_id = r.conversation_id and j.reason_key = r.reason_key
               and j.payload->>'resets_at' = refusal.payload->>'resets_at'
          ))
        )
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
     set state = 'cancelled', result = '{"reason":"legacy_pi_manual_refusal"}',
         updated_at = clock_timestamp()
    from pending_wakes w
    join retired_reasons r using (conversation_id, reason_key)
   where j.id = w.id and j.state = 'pending'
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
