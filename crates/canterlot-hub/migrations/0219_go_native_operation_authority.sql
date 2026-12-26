-- Ревизия решения растёт даже при отзыве уже выключенного разрешения:
-- старый запрос на включение не может обогнать отзыв.
alter table go_native_owner_approvals
  add column delegation_revision bigint not null default 0 check (delegation_revision >= 0),
  add column delegation_grant_id uuid,
  add constraint go_native_delegation_revision check (
    delegation_grant_id is null or delegation_revision > 0
  );

-- Старые резервы не имеют доказательства полномочий. Общий триггер
-- неизменяемости резерва защищает и эти поля.
alter table go_native_reservations
  add column authority_actor text,
  add column authority_initiator uuid,
  add column authority_origin text,
  add column authority_selection text,
  add column authority_grant_id uuid,
  add constraint go_native_reservation_authority check (
    (authority_actor is null and authority_initiator is null and authority_origin is null
      and authority_selection is null and authority_grant_id is null)
    or (
      authority_actor is not null and authority_initiator is not null
      and authority_initiator <> '00000000-0000-0000-0000-000000000000'
      and authority_origin is not null and authority_origin = 'direct'
      and authority_selection is not null and authority_selection = 'explicit'
      and ((authority_actor = 'owner' and authority_initiator = owner_id
              and authority_grant_id is null)
           or (authority_actor = 'delegate' and authority_grant_id is not null
              and authority_grant_id <> '00000000-0000-0000-0000-000000000000'))
    )
  );
