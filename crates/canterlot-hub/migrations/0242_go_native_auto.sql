-- Согласие на автоматический выбор относится к одному одобрению пары.
-- Ни прежнее делегирование, ни права управляемого аккаунта его не дают.
alter table go_native_owner_approvals
  add column auto_revision bigint not null default 0 check (auto_revision >= 0),
  add column owner_auto_grant_id uuid,
  add column delegate_auto_grant_id uuid,
  add constraint go_native_auto_revision check (
    (owner_auto_grant_id is null and delegate_auto_grant_id is null) or auto_revision > 0
  );

-- У старых команд не меняются ни инициатор, ни способ выбора. Свидетельство
-- защищает тот же запрет обновления, что и привязку профиля в резерве.
alter table go_native_reservations
  drop constraint go_native_reservation_authority,
  add constraint go_native_reservation_authority check (
    (authority_actor is null and authority_initiator is null and authority_origin is null
      and authority_selection is null and authority_grant_id is null
      and not (provenance ? 'auto_selection'))
    or (
      authority_actor is not null and authority_initiator is not null
      and authority_initiator <> '00000000-0000-0000-0000-000000000000'
      and authority_origin is not null and authority_origin in ('direct','schedule')
      and authority_selection is not null
      and ((authority_selection='explicit' and not (provenance ? 'auto_selection'))
        or (authority_selection='auto'
          and (provenance #>> '{auto_selection,grant}') is not null
          and (provenance #>> '{auto_selection,grant}')::uuid <> '00000000-0000-0000-0000-000000000000'
          and provenance ? 'auto_selection' and jsonb_typeof(provenance->'auto_selection')='object'
          and (provenance->'auto_selection') ?& array['expected_minutes','reason','candidate_index','delegation']
          and (not start_anchor or authority_actor <> 'owner'
            or provenance->'auto_selection'->'delegation' = 'null'::jsonb)
          and (authority_actor <> 'delegate'
            or provenance->'auto_selection'->>'delegation' is not distinct from authority_grant_id::text)))
      and ((authority_actor = 'owner' and authority_grant_id is null
              and (authority_origin = 'schedule' or authority_initiator = owner_id))
           or (authority_actor = 'delegate' and authority_grant_id is not null
              and authority_grant_id <> '00000000-0000-0000-0000-000000000000'))
    )
  );
