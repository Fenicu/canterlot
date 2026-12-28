-- Старое имя аккаунта не подтверждает право на нативный профиль.
-- Карточка и расписание запоминают точный выбор на момент согласования.
alter table schedules add column go_native_choice jsonb
  check (go_native_choice is null or
         (go_intent is not distinct from 'explicit' and jsonb_typeof(go_native_choice)='object'));
alter table go_request_permission_pins add column go_native_choice jsonb;

-- Инициатор расписания — срабатывание. Удаление расписания убирает
-- срабатывания, но не должно удалять свидетельства уже выданных команд.
alter table go_native_reservations
  drop constraint go_native_reservation_authority,
  add constraint go_native_reservation_authority check (
    (authority_actor is null and authority_initiator is null and authority_origin is null
      and authority_selection is null and authority_grant_id is null)
    or (
      authority_actor is not null and authority_initiator is not null
      and authority_initiator <> '00000000-0000-0000-0000-000000000000'
      and authority_origin is not null and authority_origin in ('direct','schedule')
      and authority_selection is not null and authority_selection = 'explicit'
      and ((authority_actor = 'owner' and authority_grant_id is null
              and (authority_origin = 'schedule' or authority_initiator = owner_id))
           or (authority_actor = 'delegate' and authority_grant_id is not null
              and authority_grant_id <> '00000000-0000-0000-0000-000000000000'))
    )
  );
