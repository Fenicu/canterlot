-- Для восстановления владелец подтверждает непрерывность подписки отдельно.
-- Обычная регистрация имеет тот же origin=fresh и такого решения не содержит.
-- Свидетельство остаётся на точной активации даже после следующего отката.
alter table go_confirmed_source_pins
  add column recovery_rollback_at timestamptz,
  add column recovery_trial_id uuid,
  add constraint go_recovery_evidence_complete
    check ((recovery_rollback_at is null) = (recovery_trial_id is null));
