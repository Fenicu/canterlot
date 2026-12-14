-- Подсказка следующего сообщения в основном ответе Pi, Codex и OpenCode: явное согласие
-- владельца действует со следующего исполнения, а не с отдельного запроса к модели.
-- Прежняя версия предупреждения (1) разрешала другой механизм, поэтому её согласие
-- не переносится: все строки, включая уже выключенные, снимаются, версия предупреждения
-- очищается, а ревизия только растёт. Без строки включения нет.
alter table suggestion_consent drop constraint suggestion_consent_notice;
alter table suggestion_consent drop constraint suggestion_consent_enable_notice;
-- Сначала снимаются прежние согласия: новая проверка не примет строки версии 1.
update suggestion_consent
   set enabled = false,
       notice_version = null,
       revision = case
                    when revision = 9223372036854775807 then revision
                    else revision + 1
                  end,
       updated_at = clock_timestamp();
alter table suggestion_consent
  add constraint suggestion_consent_notice
    check (notice_version is null or notice_version = 2),
  add constraint suggestion_consent_enable_notice
    check (not enabled or (notice_version is not null and notice_version = 2));

-- Подтверждённая воркером ревизия согласия, с которой главный ответ действительно
-- получил статическую инструкцию. Пусто у старых строк, выключенных ответов и любого
-- блока без положительного подтверждения; задним числом не заполняется.
alter table blocks
  add column inline_suggestion_revision bigint
    check (inline_suggestion_revision is null or inline_suggestion_revision > 0);

-- Положительный признак прямого обычного ввода владельца: его ставит только интерактивный
-- путь композера, а не ключ, расписание, отложенная отправка, ветка, агент или служебная
-- заметка. Старые строки не помечаются задним числом: без признака подсказка не хранится.
alter table inputs
  add column direct_owner_input boolean not null default false;
