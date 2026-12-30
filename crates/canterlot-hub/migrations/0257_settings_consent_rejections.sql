-- Согласие владельца на SettingsChange, признанное устаревшим уже при первом
-- открытом решении, сохраняет неавторизующий итог: задание может только закрыть
-- карточку безопасным отказом и не применяет настройку даже после восстановления.
create table settings_consent_rejections (
    request_id uuid primary key references requests(id) on delete cascade,
    reason text not null,
    recorded_at timestamptz not null default clock_timestamp()
);
