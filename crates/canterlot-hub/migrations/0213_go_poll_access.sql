-- Жёсткий отказ доступа пары переживает последующие временные ошибки и
-- инвалидацию источника до успешной публикации снимка того же авторитетного
-- источника. Последняя ошибка опроса остаётся в last_failure_* для отчётности.
alter table go_usage_poll_state
  add column hard_failure_code text,
  add constraint go_usage_poll_state_hard_failure_code_valid
    check (
      hard_failure_code is null
      or hard_failure_code in (
        'wire_invalid_key',
        'wire_unauthorized',
        'wire_account_invalid',
        'wire_access_not_confirmed',
        'wire_source_missing',
        'wire_source_changed',
        'wire_source_linked',
        'wire_source_overpermissive',
        'wire_state_invalid',
        'wire_profile_not_found',
        'wire_revision_stale'
      )
    );

update go_usage_poll_state
   set hard_failure_code = last_failure_code
 where last_failure_code in (
        'wire_invalid_key',
        'wire_unauthorized',
        'wire_account_invalid',
        'wire_access_not_confirmed',
        'wire_source_missing',
        'wire_source_changed',
        'wire_source_linked',
        'wire_source_overpermissive',
        'wire_state_invalid',
        'wire_profile_not_found',
        'wire_revision_stale'
      );
