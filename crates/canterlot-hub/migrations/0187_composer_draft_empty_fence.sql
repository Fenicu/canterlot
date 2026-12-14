-- Забор пустого поля ввода на разговор: ревизия последней успешной очистки.
-- Без строки черновика у состояния не было номера, и «создали и очистили» на другом
-- устройстве выглядело как прежнее пустое поле. Ноль — поле ещё ни разу не очищали;
-- непустая строка composer_drafts пустой не считается независимо от забора.
alter table conversations
  add column composer_draft_empty_revision bigint not null default 0
    check (composer_draft_empty_revision >= 0);
