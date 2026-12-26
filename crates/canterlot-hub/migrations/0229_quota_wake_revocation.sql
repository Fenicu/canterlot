alter table inputs
    add column quota_wake_job_id uuid,
    add column quota_wake_revoked_at timestamptz,
    add column quota_wake_no_transmit_through int not null default 0,
    add constraint inputs_quota_wake_revocation_has_provenance
        check (quota_wake_no_transmit_through >= 0 and
               (quota_wake_job_id is not null or
                (quota_wake_revoked_at is null and quota_wake_no_transmit_through = 0)));

-- Идентификатор остаётся у ввода после уборки истории таймера.
update inputs i
   set quota_wake_job_id = j.id
  from scheduled_jobs j, conversations conv, commands c
 where j.kind = 'wake' and j.state = 'fired'
   and i.conversation_id = j.conversation_id and i.owner_id = j.owner_id
   and conv.id = i.conversation_id and conv.owner_id = i.owner_id
   and c.id = i.command_id and c.conversation_id = i.conversation_id
   and c.kind in ('deliver_input', 'go_input')
   and c.payload->>'input_id' = i.id::text
   and c.payload->>'conversation_id' = i.conversation_id::text
   and j.result->>'input_id' = i.id::text
   and i.idempotency_key = 'wake:' || j.id::text
   and not i.owner_authored and i.origin->>'kind' = 'event'
   and i.origin#>>'{event,kind}' = 'limit_resumed';
