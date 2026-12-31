export interface paths {
    "/api/v1/agent-reminder-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_agent_reminder_settings"];
        put: operations["put__api_v1_agent_reminder_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/attachments": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_attachments"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/attachments/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_attachments__id_"];
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_attachments__id_"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/attachments/{id}/complete": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_attachments__id__complete"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/attachments/{id}/content": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_attachments__id__content"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head: operations["head__api_v1_attachments__id__content"];
        patch: operations["patch__api_v1_attachments__id__content"];
        trace?: never;
    };
    "/api/v1/attachments/{id}/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_attachments__id__preview"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/logout": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Выход: сеанс отзывается, cookie стирается. Cookie устройства остаётся. */
        post: operations["post__api_v1_auth_logout"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/methods": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Какие способы входа сейчас доступны: кнопка ключа доступа прячется без ключей. */
        get: operations["get__api_v1_auth_methods"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/passkey/finish": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Завершение входа по ключу. Неудача (чужой, испорченный, повторный или просроченный
         *     ответ) — 401 `invalid_credentials` и неудача перебора в корзине клиента; общая
         *     блокировка входа по паролю ключи не касается.
         */
        post: operations["post__api_v1_auth_passkey_finish"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/passkey/start": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Начало входа по ключу: все ключи владельца в `allowCredentials`, проверка пользователя
         *     обязательна. Не больше 10 начал в минуту с корзины и 500 живых обрядов всего; известное
         *     устройство общим пределом не ограничено, атакующий не запирает им вход владельца.
         */
        post: operations["post__api_v1_auth_passkey_start"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/passkeys": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_auth_passkeys"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/passkeys/register/finish": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Завершение добавления в том же сеансе, что начал его; сеанс должен быть свеж и сейчас:
         *     обряд живёт 5 минут и мог пережить свежесть.
         */
        post: operations["post__api_v1_auth_passkeys_register_finish"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/passkeys/register/start": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Начало добавления ключа: нужен свежий сеанс. Уже добавленные ключи в
         *     `excludeCredentials`, `residentKey: preferred`.
         */
        post: operations["post__api_v1_auth_passkeys_register_start"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/passkeys/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        /** Удаление ключа: нужен свежий сеанс. Ответ — оставшиеся ключи. */
        delete: operations["delete__api_v1_auth_passkeys__id_"];
        options?: never;
        head?: never;
        /** Новое имя ключа; свежести не требует. */
        patch: operations["patch__api_v1_auth_passkeys__id_"];
        trace?: never;
    };
    "/api/v1/auth/password": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Задать или сменить пароль. Смена несёт `current_password`; первый пароль требует
         *     свежего сеанса. Успех завершает все остальные сеансы и делает текущий свежим.
         *     Если за время проверки пароль сменил другой запрос, ответ `409 version_conflict`;
         *     если этот сеанс тем временем завершили — `401 session_revoked`. В обоих случаях
         *     ничего не записано.
         */
        put: operations["put__api_v1_auth_password"];
        /**
         * Вход по логину и паролю. Неверный логин, неверный пароль и отсутствие пароля дают
         *     один и тот же 401 и одну проверку argon2.
         */
        post: operations["post__api_v1_auth_password"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/qr/approve": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Разрешить вход: новое устройство получит сеанс с `approved_by` = текущий сеанс.
         *     Такой сеанс несвеж и завершается вместе с подтвердившим (каскад). Один сеанс держит
         *     не больше 5 живых или ждущих выдачи входов, подтверждённых им.
         */
        post: operations["post__api_v1_auth_qr_approve"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/qr/deny": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_auth_qr_deny"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/qr/inspect": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Открыть код на устройстве с сеансом: запрос переходит в `scanned`, опрос нового
         *     устройства показывает «Код отсканирован».
         */
        post: operations["post__api_v1_auth_qr_inspect"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/qr/poll": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Долгий опрос: до 25 секунд, перепроверка строки каждые 500 мс или по уведомлению
         *     шины (работает между процессами). Опрос, увидевший `approved`, создаёт сеанс; из
         *     двух одновременных его получает ровно один, второй видит `expired`.
         */
        post: operations["post__api_v1_auth_qr_poll"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/qr/start": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Новый код входа на 60 секунд. Не больше 10 запусков в минуту и 5 ожидающих кодов
         *     с одной корзины адресов, 20 ожидающих кодов всего; сверх предела 429 сразу.
         */
        post: operations["post__api_v1_auth_qr_start"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/reauth/passkey/finish": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Завершение повторного входа: сеанс свеж 10 минут. Неудача — 403 `passkey_rejected`
         *     и неудача перебора (сеанс при этом жив).
         */
        post: operations["post__api_v1_auth_reauth_passkey_finish"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/reauth/passkey/start": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Повторный вход ключом: обряд привязан к текущему сеансу. */
        post: operations["post__api_v1_auth_reauth_passkey_start"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/reauth/password": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Повторный вход паролем: сеанс становится свежим на 10 минут. То же ключом доступа —
         *     `/reauth/passkey/*` (`http::signin_passkeys`).
         */
        post: operations["post__api_v1_auth_reauth_password"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/recovery": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Вход по ссылке восстановления: одноразовый токен из `canterlot-hub auth recovery-link`. */
        post: operations["post__api_v1_auth_recovery"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/sessions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_auth_sessions"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/sessions/revoke-others": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** «Завершить все остальные сеансы». Требует свежего сеанса. */
        post: operations["post__api_v1_auth_sessions_revoke_others"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/auth/sessions/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        /**
         * Завершает сеанс. Свой сеанс — это выход; чужой требует свежего сеанса и уносит
         *     каскадом сеансы, вход которых он подтвердил.
         */
        delete: operations["delete__api_v1_auth_sessions__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_auth_sessions__id_"];
        trace?: never;
    };
    "/api/v1/auth/settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        /** Срок бездействия для всех сеансов, включая текущий; cookie текущего получает новый срок. */
        patch: operations["patch__api_v1_auth_settings"];
        trace?: never;
    };
    "/api/v1/bookmarks": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_bookmarks"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/claude-auto-memory-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_claude_auto_memory_settings"];
        put: operations["put__api_v1_claude_auto_memory_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/cloud/budget": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Бюджет облака: настройки владельца, расход текущего месяца и цены профилей. */
        get: operations["get__api_v1_cloud_budget"];
        /** Изменить бюджет и режим: устаревшая ревизия меняет ничего и даёт 409. */
        put: operations["put__api_v1_cloud_budget"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/cloud/budget/clear-block": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Снять блок провайдера: снова разрешить создание окон. */
        post: operations["post__api_v1_cloud_budget_clear_block"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/cloud/proposals": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Форма владельца «Запустить облачный раннер»: создаёт карточку, не окно. */
        post: operations["post__api_v1_cloud_proposals"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/cloud/windows": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_cloud_windows"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/cloud/windows/{id}/delete": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_cloud_windows__id__delete"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/config": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Лимиты и пороги, которыми клиент проверяет ввод до отправки. */
        get: operations["get__api_v1_config"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/continuation-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_continuation_settings"];
        put: operations["put__api_v1_continuation_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations"];
        put?: never;
        post: operations["post__api_v1_conversations"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/go-native": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations_go_native"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/go-native-auto": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations_go_native_auto"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/go-native-auto/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations_go_native_auto_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id_"];
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_conversations__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_conversations__id_"];
        trace?: never;
    };
    "/api/v1/conversations/{id}/accept": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__accept"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/alarms": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__alarms"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/alarms/{alarm_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_conversations__id__alarms__alarm_id_"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/auto-resume": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Одноразовое «Продолжить при сбросе»: обычная пауза лимита становится удержанием
         *     с продолжением после подтверждённого сброса; «кранч» остаётся выключенным.
         */
        post: operations["post__api_v1_conversations__id__auto_resume"];
        /**
         * Отказ от одноразового продолжения: задание пробуждения отменяется, пауза лимита
         *     возвращается с прежними провайдером, окном и сроком сброса.
         */
        delete: operations["delete__api_v1_conversations__id__auto_resume"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/blocks/{block_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__blocks__block_id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/bookmarks": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__bookmarks"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/bookmarks/{kind}/{target_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_conversations__id__bookmarks__kind___target_id_"];
        post?: never;
        delete: operations["delete__api_v1_conversations__id__bookmarks__kind___target_id_"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/branch": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__branch"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/compact": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__compact"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/crunch": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_conversations__id__crunch"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/delegation": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__delegation"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/draft": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__draft"];
        put: operations["put__api_v1_conversations__id__draft"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/executions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__executions"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/goal": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__goal"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/groups": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_conversations__id__groups"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/groups/{group_id}/pin": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_conversations__id__groups__group_id__pin"];
        post?: never;
        delete: operations["delete__api_v1_conversations__id__groups__group_id__pin"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/history": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__history"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/hung-episodes/{episode_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__hung_episodes__episode_id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/hung-episodes/{episode_id}/interrupt": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__hung_episodes__episode_id__interrupt"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/hung-episodes/{episode_id}/steer": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__hung_episodes__episode_id__steer"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/images": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__images"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/inline-suggestion": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__inline_suggestion"];
        put?: never;
        post: operations["post__api_v1_conversations__id__inline_suggestion"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/inputs": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__inputs"];
        put?: never;
        post: operations["post__api_v1_conversations__id__inputs"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/inputs/{input_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_conversations__id__inputs__input_id_"];
        trace?: never;
    };
    "/api/v1/conversations/{id}/inputs/{input_id}/send-now": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__inputs__input_id__send_now"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/instructions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__instructions"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/instructions/{file_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__instructions__file_id_"];
        put: operations["put__api_v1_conversations__id__instructions__file_id_"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/interrupt": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__interrupt"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/lanes/{block_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__lanes__block_id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/notifications": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /** «Без уведомлений»: все пуши сессии и её делегатов выключаются или включаются. */
        put: operations["put__api_v1_conversations__id__notifications"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/nudge": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__nudge"];
        put: operations["put__api_v1_conversations__id__nudge"];
        post?: never;
        delete: operations["delete__api_v1_conversations__id__nudge"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/nudge/events": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__nudge_events"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/queue/continue": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__queue_continue"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/read": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__read"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/requests/{request_id}/decision": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__requests__request_id__decision"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/resolve-owner-lost": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__resolve_owner_lost"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/restore": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__restore"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/resume": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__resume"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/rewind": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__rewind"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/rewinds": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__rewinds"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/rewinds/{rewind_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__rewinds__rewind_id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/rewinds/{rewind_id}/undo": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__rewinds__rewind_id__undo"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/routine-reports/{report_id}/dismiss": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * «Завершить» на карточке рутины: карточка уходит из ленты у всех клиентов
         *     (`routine_report_dismissed`). Повтор безвреден и второго события не даёт; текст отчёта
         *     остаётся в истории запусков расписания.
         */
        post: operations["post__api_v1_conversations__id__routine_reports__report_id__dismiss"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/runs/{run_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__runs__run_id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/scheduled": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__scheduled"];
        put?: never;
        post: operations["post__api_v1_conversations__id__scheduled"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/secret-requests": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__secret_requests"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/session-catalog": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__session_catalog"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_conversations__id__settings"];
        trace?: never;
    };
    "/api/v1/conversations/{id}/side": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__side"];
        delete: operations["delete__api_v1_conversations__id__side"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/snapshot": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__snapshot"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/snooze": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /** Отложить сессию до абсолютного времени: не дальше тридцати дней вперёд. */
        put: operations["put__api_v1_conversations__id__snooze"];
        post?: never;
        /** Вернуть отложенную сессию сразу. */
        delete: operations["delete__api_v1_conversations__id__snooze"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/spawn-queue": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__spawn_queue"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/spawn-queue/{queue_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_conversations__id__spawn_queue__queue_id_"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/spawn-queue/{queue_id}/start-now": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__spawn_queue__queue_id__start_now"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/spend-reserve": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Текущее удержание резерва и данные для подтверждения. Чтение без записи:
         *     старый резерв без эпизода требует явной подготовки.
         */
        get: operations["get__api_v1_conversations__id__spend_reserve"];
        put?: never;
        /**
         * Ручное продолжение одной сессии за счёт недельного резерва до сброса недели.
         *     Тело — показанное владельцу доказательство удержания; без него действие не
         *     принимается и старый путь без защиты не остаётся.
         */
        post: operations["post__api_v1_conversations__id__spend_reserve"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/spend-reserve/prepare": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Явная не-расходная подготовка старого активного резерва без эпизода. */
        post: operations["post__api_v1_conversations__id__spend_reserve_prepare"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/stop": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_conversations__id__stop"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/trash": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_conversations__id__trash"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/conversations/{id}/usage": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_conversations__id__usage"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/dictation": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_dictation"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/dictation/status": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_dictation_status"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/dictation/terms": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_dictation_terms"];
        put: operations["put__api_v1_dictation_terms"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/dictation/warm": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Прогрев движка перед первой записью. Ответ не ждёт загрузки и не зависит от
         *     службы: её состояние показывает `GET /api/v1/dictation/status`.
         */
        post: operations["post__api_v1_dictation_warm"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/events": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_events"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-accounts": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_go_accounts"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-accounts/conversion/confirm": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_go_accounts_conversion_confirm"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-accounts/conversion/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_go_accounts_conversion_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-accounts/legacy-polling": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_go_accounts_legacy_polling"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-accounts/native-pair": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_go_accounts_native_pair"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-accounts/{account}/permissions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_go_accounts__account__permissions"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/go-selection-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_go_selection_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/groups": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_groups"];
        put?: never;
        post: operations["post__api_v1_groups"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/groups/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_groups__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_groups__id_"];
        trace?: never;
    };
    "/api/v1/hibernate-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_hibernate_settings"];
        put: operations["put__api_v1_hibernate_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/hub-release": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_hub_release"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/hub-release/apply": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_hub_release_apply"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/hub-release/check": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_hub_release_check"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/hub-release/requests/{request_id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_hub_release_requests__request_id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/inputs/{id}/cancel": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_inputs__id__cancel"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/jobs": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_jobs"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/jobs/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_jobs__id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/jobs/{id}/cancel": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_jobs__id__cancel"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/jobs/{id}/log": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_jobs__id__log"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limit-display": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_limit_display"];
        put: operations["put__api_v1_limit_display"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limit-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_limit_settings"];
        put: operations["put__api_v1_limit_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limit-sources": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_limit_sources"];
        put: operations["put__api_v1_limit_sources"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limit-sources/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_limit_sources_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limits": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_limits"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limits/history": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_limits_history"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/limits/refresh": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_limits_refresh"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/join-codes": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Заводит машину «ожидает подключения» и выдаёт одноразовый код на 15 минут. */
        post: operations["post__api_v1_machines_join_codes"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/pending": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Машины, которые ждут подключения по коду. Кодов в ответе нет. */
        get: operations["get__api_v1_machines_pending"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/archive": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_machines__id__archive"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/claude-histories": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__claude_histories"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/diagnostics": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__diagnostics"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/harnesses/opencode/login": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__harnesses_opencode_login"];
        put?: never;
        post: operations["post__api_v1_machines__id__harnesses_opencode_login"];
        delete: operations["delete__api_v1_machines__id__harnesses_opencode_login"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_machines__id__harnesses_opencode_login"];
        trace?: never;
    };
    "/api/v1/machines/{id}/join-code": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** «Новый код»: прежний код и токен из потерянного ответа перестают действовать. */
        post: operations["post__api_v1_machines__id__join_code"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/mcp-servers": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__mcp_servers"];
        put?: never;
        post: operations["post__api_v1_machines__id__mcp_servers"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/mcp-servers/delegation": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_machines__id__mcp_servers_delegation"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/mcp-servers/{name}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_machines__id__mcp_servers__name_"];
        post?: never;
        delete: operations["delete__api_v1_machines__id__mcp_servers__name_"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/mcp-servers/{name}/enabled": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_machines__id__mcp_servers__name__enabled"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/opencode-catalog": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__opencode_catalog"];
        put: operations["put__api_v1_machines__id__opencode_catalog"];
        post?: never;
        delete: operations["delete__api_v1_machines__id__opencode_catalog"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/opencode-catalog/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_machines__id__opencode_catalog_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/owner-instructions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__owner_instructions"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/owner-instructions/file": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__owner_instructions_file"];
        put: operations["put__api_v1_machines__id__owner_instructions_file"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/pending": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        /** «Отозвать»: ожидающая машина удаляется вместе с кодом и токеном. */
        delete: operations["delete__api_v1_machines__id__pending"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/remote-work": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Меняет выключатель только владелец и только здесь: ни инструмент агента, ни
         *     `settings_propose_*` до него не доходят. Строка машины берётся `for update`, и запуск
         *     делегата, читающий её `for share`, после выключения новый удалённый запуск не проведёт.
         */
        put: operations["put__api_v1_machines__id__remote_work"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/revoke": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        /**
         * Сеанс браузера не привязан к машине. Не даём из него оборвать собственное исполнение,
         *     работу несущей или управляемый раннер, которому облачное окно может выдать новый токен.
         */
        post: operations["post__api_v1_machines__id__revoke"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/workdirs/recent": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__workdirs_recent"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/machines/{id}/workdirs/suggest": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_machines__id__workdirs_suggest"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/maintenance": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_maintenance"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/me": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Личность владельца; PWA привязывает к `owner_id` локальные данные. */
        get: operations["get__api_v1_me"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/media/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_media__id_"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/media/{id}/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_media__id__preview"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/memory": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_memory"];
        put?: never;
        post: operations["post__api_v1_memory"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/memory/usage": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_memory_usage"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/memory/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_memory__id_"];
        put: operations["put__api_v1_memory__id_"];
        post?: never;
        delete: operations["delete__api_v1_memory__id_"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/memory/{id}/archive": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_memory__id__archive"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/memory/{id}/restore": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_memory__id__restore"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/memory/{id}/revisions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_memory__id__revisions"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/message-snippets": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_message_snippets"];
        put?: never;
        post: operations["post__api_v1_message_snippets"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/message-snippets/order": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put: operations["put__api_v1_message_snippets_order"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/message-snippets/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_message_snippets__id_"];
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_message_snippets__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_message_snippets__id_"];
        trace?: never;
    };
    "/api/v1/model-benchmarks": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_model_benchmarks"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/model-benchmarks/refresh": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_model_benchmarks_refresh"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/model-usage": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_model_usage"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/openapi.json": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Машиночитаемый контракт API (`docs/api/openapi.json`). */
        get: operations["get__api_v1_openapi_json"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/plan": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_plan"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/presence": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_presence"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/presets": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_presets"];
        put?: never;
        post: operations["post__api_v1_presets"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/presets/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_presets__id_"];
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_presets__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_presets__id_"];
        trace?: never;
    };
    "/api/v1/prompt-suggestion-settings": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_prompt_suggestion_settings"];
        put: operations["put__api_v1_prompt_suggestion_settings"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/provider-billing": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_provider_billing"];
        put: operations["put__api_v1_provider_billing"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/routing-policy": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_routing_policy"];
        put: operations["put__api_v1_routing_policy"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/routing-policy/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_routing_policy_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/scheduled/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_scheduled__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_scheduled__id_"];
        trace?: never;
    };
    "/api/v1/schedules": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_schedules"];
        put?: never;
        post: operations["post__api_v1_schedules"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/defaults": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_schedules_defaults"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/native-auto-preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_schedules_native_auto_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/preview": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_schedules_preview"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/{id}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_schedules__id_"];
        put?: never;
        post?: never;
        delete: operations["delete__api_v1_schedules__id_"];
        options?: never;
        head?: never;
        patch: operations["patch__api_v1_schedules__id_"];
        trace?: never;
    };
    "/api/v1/schedules/{id}/pause": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_schedules__id__pause"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/{id}/resume": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_schedules__id__resume"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/{id}/run": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_schedules__id__run"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/schedules/{id}/runs": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_schedules__id__runs"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/search": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_search"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/secret-requests/{id}/answer": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_secret_requests__id__answer"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/secret-requests/{id}/revoke": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["post__api_v1_secret_requests__id__revoke"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/snapshot/conversations": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_snapshot_conversations"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/snapshot/machines": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_snapshot_machines"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/spawn-whitelist": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_spawn_whitelist"];
        put: operations["put__api_v1_spawn_whitelist"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/subscriptions": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_subscriptions"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/suggestion-consent/{harness}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_suggestion_consent__harness_"];
        put: operations["put__api_v1_suggestion_consent__harness_"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/updates": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_updates"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/api/v1/ws": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["get__api_v1_ws"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/healthz": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Живость процесса: без личности и без обращения к базе. */
        get: operations["get__healthz"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/readyz": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Готовность: база отвечает, а запись установки совпадает с состоянием процесса и манифестом. */
        get: operations["get__readyz"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
}
export type webhooks = Record<string, never>;
export interface components {
    schemas: {
        AcceptBody: {
            /** @description Убрать рабочую копию, даже если в ней есть незафиксированные изменения. */
            force?: boolean;
        };
        /** @enum {string} */
        AcceptState: "stopping" | "removing" | "done";
        AcceptView: {
            state: components["schemas"]["AcceptState"];
        };
        /** @description Незавершённый откат: история свежей сессии ещё не принята. */
        ActiveRewindView: {
            /** Format: uuid */
            id: string;
            state: components["schemas"]["RewindState"];
        };
        ActivityConfigView: {
            /** Format: int64 */
            stalled_generating_secs: number;
            /** Format: int64 */
            stalled_tool_secs: number;
        };
        /** @enum {string} */
        ActivityState: "idle" | "working" | "waiting_for_user" | "stalled" | "quota_paused" | "failed" | "stopped";
        ActivityView: {
            evidence: components["schemas"]["Evidence"];
            since: string;
            state: components["schemas"]["ActivityState"];
        };
        AgentReminderSettings: {
            /** @description Напоминать оркестратору об устаревших задачах его плана. */
            plan_enabled: boolean;
            /** @description Напоминать агенту о списке задач, который давно не менялся. */
            todo_enabled: boolean;
        };
        /** @description Один сработавший будильник пачки: те же поля, что и у одиночного события. */
        AlarmEvent: {
            /** Format: uuid */
            alarm_id?: string | null;
            alarm_key?: string | null;
            alarm_path?: string | null;
            /** Format: int64 */
            alarm_size?: number | null;
            /** Format: date-time */
            armed_at?: string | null;
            condition?: unknown;
            fired_reason?: string | null;
            note?: string | null;
            sessions?: components["schemas"]["AlarmSession"][] | null;
        };
        AlarmList: {
            alarms: components["schemas"]["AlarmView"][];
        };
        /** @description Одна цель условия `session_state` на момент срабатывания. */
        AlarmSession: {
            /** Format: uuid */
            id: string;
            state: string;
            title: string;
        };
        /** @description То, что видят PWA и HTTP: без заметки и без внутренних отметок. */
        AlarmView: {
            /** @description Учётная запись провайдера, закреплённая при взводе; только у `limit_reset`. */
            account?: string | null;
            /** Format: uuid */
            alarm_id: string;
            batch: boolean;
            /** Format: double */
            below_percent?: number | null;
            condition: string;
            /** Format: uuid */
            conversation_id: string;
            created_at: string;
            deadline_at?: string | null;
            failure_reason?: string | null;
            fired_at?: string | null;
            fired_reason?: string | null;
            fires_at?: string | null;
            /**
             * Format: double
             * @description Разобранное условие `machine` для подписей PWA на русском.
             */
            free_disk_gb_above?: number | null;
            fresh?: boolean | null;
            key?: string | null;
            kind: string;
            /** Format: double */
            load_per_core_below?: number | null;
            /** Format: double */
            mem_available_gb_above?: number | null;
            /** Format: int64 */
            min_bytes?: number | null;
            note?: string | null;
            /** Format: int64 */
            note_bytes: number;
            only_on_timeout: boolean;
            /** @description Разобранное условие `file` для подписей PWA на русском. */
            path?: string | null;
            /** @description Разобранное условие `limit_reset` для подписей PWA на русском. */
            provider?: string | null;
            read_head?: boolean | null;
            session_ids: string[];
            state: string;
            states: string[];
            window?: string | null;
        };
        /**
         * @description `{"value": "..."}` или `{"decline": true}`. Значение не сериализуется и не
         *     хешируется нигде, кроме одного управляющего сообщения.
         */
        AnswerBody: {
            /** @description `true` — владелец отказал. */
            decline?: boolean;
            /** @description Значение секрета; ровно одно из двух полей. */
            value?: string;
        };
        /**
         * @description Применённый пресет в эффективных настройках: ссылка, название и версии.
         *     Текста здесь нет — только снимок запуска везёт текст.
         */
        AppliedPreset: {
            /** Format: int64 */
            current_revision?: number | null;
            deleted: boolean;
            id: string;
            kind: components["schemas"]["PresetKind"];
            /** Format: int64 */
            revision?: number | null;
            title: string;
        };
        /** @description Тело `POST /api/v1/hub-release/apply`. */
        ApplyBody: {
            /** @description Целевая версия; должна совпадать с последним известным выпуском. */
            version: string;
        };
        /** @description Адресное состояние заявки обновления по её `request_id` (или подтверждённому `run_id`). */
        ApplyStateView: {
            current?: components["schemas"]["RunView"] | null;
            /**
             * Format: int64
             * @description Оценка ожидания по монотонной шкале того же процесса; `null`, если интервал неизвестен.
             */
            elapsed_seconds?: number | null;
            /** @description Источник оценки: `hub_monotonic` или `unknown`. */
            elapsed_source: string;
            last?: components["schemas"]["RunView"] | null;
            /** @description Время этого чтения на хабе, RFC 3339. */
            observed_at: string;
            /** @description Идентификатор заявки; `null` у старой записи только с `run_id`. */
            request_id?: string | null;
            /** @description Время записи заявки на хабе, RFC 3339. */
            requested_at: string;
            /** @description Номер хода, выделенный при регистрации заявки, в том числе до подтверждения. */
            reserved_run_id?: string | null;
            /**
             * Format: int64
             * @description Ревизия наблюдённого хода именно этой заявки; чужая ревизия не подставляется.
             */
            revision?: number | null;
            /** @description Подтверждённый номер хода; `null`, пока связь не подтверждена. */
            run_id?: string | null;
            /** @description Состояние связи: `reserved`, `refused`, `dispatching`, `pending`, `confirmed` или `ambiguous`. */
            state: string;
            /** @description Неизменная цель исходной заявки; `null` у старой записи без намерения. */
            version?: string | null;
        };
        /** @description Ответ `POST /api/v1/hub-release/apply`: заведённый ход обновления. */
        ApplyView: {
            run_id: string;
        };
        ArchiveMemoryBody: {
            /** @description Обязателен: `work` или `personal`. */
            domain?: string | null;
            /** Format: int32 */
            expected_version?: number | null;
        };
        /** @enum {string} */
        ArchiveReason: "crunch" | "scheduled" | "live_execution";
        AttachmentRecord: {
            /** Format: uuid */
            conversation_id: string;
            fail_reason?: string | null;
            /** Format: uuid */
            id: string;
            mime: string;
            name: string;
            sha256: string;
            /** Format: int64 */
            size: number;
            state: string;
            /** Format: int64 */
            uploaded_bytes?: number | null;
        };
        AttachmentView: {
            /** Format: uuid */
            attachment_id: string;
            image: boolean;
            mime: string;
            name: string;
            sha256: string;
            /** Format: int64 */
            size: number;
        };
        AttributeView: {
            /** @description Сессия принята родителем через `session_accept`: живёт в архиве до срока хранения. */
            accepted?: boolean;
            archived: boolean;
            color?: string | null;
            created_at: string;
            group_pins: components["schemas"]["GroupPinView"][];
            groups: string[];
            harness: components["schemas"]["HarnessRef"];
            /** Format: uuid */
            id: string;
            machine: components["schemas"]["MachineRef"];
            /** @description Владелец выключил пуши этой сессии и её делегатов. */
            notifications_muted?: boolean;
            /** Format: uuid */
            parent_id?: string | null;
            pinned: boolean;
            /**
             * Format: uuid
             * @description Родитель бокового чата; `None` у обычной сессии.
             */
            side_of?: string | null;
            /** Format: int32 */
            spawn_depth?: number;
            title: string;
            title_source: string;
            /** @description Сессия в корзине владельца: видна только на своей странице и во вкладке «Корзина». */
            trashed?: boolean;
            trashed_at?: string | null;
            workdir: string;
            worktree?: components["schemas"]["WorktreeView"] | null;
        };
        Attributes: {
            archived?: boolean | null;
            color?: string | null;
            force?: boolean;
            pinned?: boolean | null;
            title?: string | null;
        };
        AuthSettingsBody: {
            /**
             * Format: int32
             * @description 7, 30, 90, 180 или 365.
             */
            idle_timeout_days: number;
        };
        AuthSettingsView: {
            /** Format: int32 */
            idle_timeout_days: number;
        };
        /** @description Пустой объект на один выпуск: старые вкладки PWA читают `config.auth.logout_url`. */
        AuthView: Record<string, never>;
        BackgroundTaskView: {
            /**
             * Format: uuid
             * @description Блок вызова Agent или Bash.
             */
            block_id?: string | null;
            description: string;
            /** Format: date-time */
            ended_at?: string | null;
            /** @description `agent` или `bash`. */
            kind: string;
            parent_task_id?: string | null;
            /** Format: date-time */
            started_at: string;
            /** @description `running`, `completed`, `failed` или `stopped`. */
            state: string;
            task_id: string;
        };
        /** @description Остаток квоты API в статусе. */
        BenchmarkBudgetView: {
            /** Format: int64 */
            remaining: number;
            reset_at?: string | null;
        };
        /**
         * @description Состояние справочных данных для PWA: когда обновлено, когда обновится снова,
         *     последняя попытка и остаток квоты.
         */
        BenchmarkStatusView: {
            budget?: components["schemas"]["BenchmarkBudgetView"] | null;
            enabled: boolean;
            fetched_at?: string | null;
            last_attempt_at?: string | null;
            last_error?: string | null;
            next_refresh_at?: string | null;
        };
        /** @description Что API отдаёт у модели каталога. Нет значения — поля нет. */
        BenchmarkView: {
            fetched_at: string;
            /** Format: double */
            intelligence_index?: number | null;
            /**
             * Format: int32
             * @description Место среди моделей снимка с индексом; равные индексы делят место.
             */
            intelligence_rank?: number | null;
            /**
             * Format: int32
             * @description Сколько моделей снимка имеют индекс: знаменатель места.
             */
            ranked_total?: number | null;
            source_name: string;
            source_slug: string;
        };
        /**
         * Format: binary
         * @description Двоичное содержимое файла.
         */
        BinaryContent: string;
        BlockPage: {
            checksum?: string | null;
            content: string;
            /** Format: int64 */
            next_offset?: number | null;
            /** Format: int64 */
            offset: number;
            /** Format: int64 */
            rev: number;
            state: string;
            /** Format: int64 */
            total_bytes: number;
        };
        BlockView: {
            agent: string;
            /**
             * @description Set to `"cli_policy"` when the tool ran without an `approve` prompt
             *     while the effective mode was not `bypassPermissions`.
             */
            approved_by?: string | null;
            block_kind: string;
            content: string;
            /** Format: int64 */
            content_bytes: number;
            content_truncated: boolean;
            created_at: string;
            created_seq: string;
            /** @description Файлы, которые агент отдал владельцу; появляются после `block_file_attached`. */
            files: components["schemas"]["FileView"][];
            finished_at?: string | null;
            /** Format: uuid */
            id: string;
            incomplete_reason?: string | null;
            /** Format: uuid */
            input_command_id?: string | null;
            /** Format: int64 */
            line_count: number;
            /** @description Подтверждённое происхождение основного видимого текста ответа; у старых строк false. */
            main_assistant_text: boolean;
            /** @description Картинки, на которые смотрел агент; появляются после `block_media_attached`. */
            media: components["schemas"]["MediaView"][];
            model: string;
            /** Format: uuid */
            parent_block_id?: string | null;
            /** Format: int64 */
            rev: number;
            revision_gap: boolean;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
            started_at: string;
            state: string;
            summary?: string | null;
            tool_name?: string | null;
        };
        BookmarkPage: {
            bookmarks: components["schemas"]["BookmarkView"][];
            next_cursor: string | null;
        };
        /**
         * @description Закладка с полями перехода, как у совпадения поиска: `block_id` или `input_id` и `seq`
         *     открывают ленту на нужном месте, `jump_seq` — место верхнего предка (у закладки это
         *     всегда сама цель: вложенные блоки не бронируются).
         */
        BookmarkView: {
            agent: string | null;
            archived: boolean;
            /** Format: uuid */
            block_id: string | null;
            /** Format: uuid */
            conversation_id: string;
            conversation_title: string;
            created_at: string;
            excerpt: string;
            harness: string;
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            input_id: string | null;
            /** Format: int64 */
            jump_seq: number;
            kind: components["schemas"]["HitKind"];
            model: string;
            origin_kind: components["schemas"]["OriginKind"] | null;
            /** @description `owner` у ввода и `agent` у блока; имя агента — в `agent`. */
            role: string;
            /** Format: int64 */
            seq: number;
            target_created_at: string;
            /** Format: uuid */
            target_id: string;
            target_kind: components["schemas"]["TargetKind"];
        };
        BranchBase: {
            /** @description Ветка git исходной сессии, если та работает в рабочей копии. */
            branch?: string | null;
            /** @description Коммит хода; `null` у `current_head` — его узнает только машина при создании. */
            commit?: string | null;
            source: components["schemas"]["BranchBaseSource"];
        };
        /**
         * @description Откуда взят коммит рабочей копии ветки.
         * @enum {string}
         */
        BranchBaseSource: "message" | "current_head" | "no_git";
        /**
         * @description Что ветвить и с какими словами начать новую сессию. Лишние поля (например, история от
         *     клиента) молча отбрасываются: хаб собирает её сам.
         */
        BranchFrom: {
            /** @description Вложения исходной сессии, которые уходят с сообщением. */
            attachment_ids?: string[];
            /** Format: uuid */
            conversation_id: string;
            /**
             * Format: uuid
             * @description Сообщение владельца, с которого начинается ветка.
             */
            input_id: string;
            /** @description Текст этого сообщения, возможно исправленный владельцем. */
            text: string;
        };
        BranchMessage: {
            attachment_ids: string[];
            attachments: components["schemas"]["AttachmentView"][];
            text: string;
        };
        /** @description Что получит ветка, если создать её с этого сообщения. */
        BranchPreview: {
            base: components["schemas"]["BranchBase"];
            /** Format: uuid */
            conversation_id: string;
            effort: string;
            /** @description История строго до сообщения в Markdown. */
            excerpt: string;
            /** Format: int64 */
            excerpt_bytes: number;
            harness: string;
            /** Format: uuid */
            input_id: string;
            /** Format: uuid */
            machine_id: string;
            message: components["schemas"]["BranchMessage"];
            model: string;
            permission_mode: string;
            /** @description Путь старта, пересчитанный для запрошенных агента и модели. */
            start_path: components["schemas"]["BranchStartPath"];
            start_reason?: components["schemas"]["BranchStartReason"] | null;
            title: string;
            /** @description Начало истории опущено по пределу размера. */
            truncated: boolean;
            /** @description Исходный каталог: его и называет `workdir` запроса создания. */
            workdir: string;
        };
        /**
         * @description Зафиксированный путь старта ветки: нативный форк родной сессии источника или передача
         *     истории текстом.
         * @enum {string}
         */
        BranchStartPath: "native" | "text";
        /**
         * @description Почему ветка не может быть нативной. Пусто у нативной записи.
         * @enum {string}
         */
        BranchStartReason: "harness_unsupported" | "harness_differs" | "machine_mismatch" | "no_cut_point" | "execution_rewound" | "prefix_inside_cut" | "capability_missing" | "compaction_boundary" | "model_unknown" | "media_incompatible" | "fork_failed";
        /** @description Строка ленты: эта сессия — ветка другой. */
        BranchView: {
            base_commit?: string | null;
            base_source: components["schemas"]["BranchBaseSource"];
            created_at: string;
            created_seq: string;
            /** Format: uuid */
            id: string;
            /**
             * Format: uuid
             * @description Первый ввод этой сессии: в нём предисловие с историей и сообщение.
             */
            input_id: string;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
            /**
             * Format: uuid
             * @description `null`, когда исходная сессия окончательно удалена.
             */
            source_conversation_id?: string | null;
            /** Format: uuid */
            source_input_id?: string | null;
            /** @description Название на момент ветвления; у удалённой исходной сессии пустое. */
            source_title: string;
        };
        /** @description Всё, что показывает экран бюджета владельца и инструмент `runners_list`. */
        BudgetView: {
            auto_mode: boolean;
            /** @description Облако настроено на хабе: без этого настройки бюджета показывать нечего. */
            configured: boolean;
            /** @description Месяц, за который посчитан расход (`YYYY-MM`, Европа/Москва). */
            month: string;
            /** Format: int64 */
            monthly_budget_kopecks: number;
            /** @description Профили из конфигурации с текущими ставками часа (только чтение). */
            profiles: components["schemas"]["ProfileView"][];
            /** Format: date-time */
            provider_block_at?: string | null;
            provider_block_code?: string | null;
            /** Format: int64 */
            remaining_kopecks: number;
            /** Format: int64 */
            revision: number;
            /**
             * Format: int64
             * @description Законченные окна по итоговой цене плюс живые по резерву, а если живое окно уже стоит
             *     дороже резерва, по набежавшей цене.
             */
            spent_kopecks: number;
        };
        CacheHint: {
            /**
             * Format: int64
             * @description Простой между ходами в минутах; только у `expired`.
             */
            idle_minutes?: number | null;
            kind: components["schemas"]["CacheHintKind"];
        };
        /** @enum {string} */
        CacheHintKind: "expired" | "model_changed" | "compaction" | "rebuilt";
        CancelOutcome: "cancelled" | {
            cancel_requested: {
                /** Format: uuid */
                cancel_command_id: string;
            };
        } | {
            too_late: {
                state: components["schemas"]["InputState"];
            };
        };
        /**
         * @description Итог отказа от одноразового продолжения.
         * @enum {string}
         */
        CancelResumeOutcome: "cancelled" | "not_pending";
        /** @description Кандидат типа задачи. */
        Candidate: {
            effort?: string | null;
            exclude_workdirs?: string[];
            go_intent?: components["schemas"]["GoIntentInput"] | null;
            harness: string;
            levels?: string[] | null;
            model: string;
            nudge?: unknown;
            preset?: string | null;
            /** Format: int64 */
            watchdog_minutes?: number | null;
        };
        CatalogView: {
            /** @description Подсказка аргумента, если CLI её сообщает. */
            argument_hint: string;
            /** @description Короткое описание для подсказки в меню. */
            description: string;
            /** @description `command` или `skill`. */
            kind: string;
            /** @description Имя без ведущего слеша: вставляется как `/<name> `. */
            name: string;
        };
        /** @enum {string} */
        ClaudeAutoMemory: "on" | "off";
        ClaudeAutoMemorySettings: {
            /** @description Встроенная автопамять Claude Code в сессиях режима «как у владельца». */
            claude_auto_memory: components["schemas"]["ClaudeAutoMemory"];
        };
        ClaudeHistoryList: {
            histories: components["schemas"]["ClaudeHistoryView"][];
        };
        ClaudeHistoryView: {
            id: string;
            /** Format: int64 */
            modified_at_ms: number;
            preview: string;
            /** Format: int64 */
            size: number;
        };
        /** @description Окно для клиентов: деньги в копейках, время RFC 3339. */
        CloudWindowView: {
            /**
             * Format: int64
             * @description Ставка часа машины с публичным адресом: платится, пока машина есть в каталоге.
             */
            compute_kopecks_per_hour: number;
            /**
             * Format: int64
             * @description Оценка расхода живого окна по секундам с вызова создания, по каждой ставке отдельно.
             *     Оценка осторожная: остановленная машина считается по полной ставке.
             */
            cost_so_far_kopecks: number;
            /** Format: date-time */
            created_at: string;
            /** Format: date-time */
            delete_confirmed_at?: string | null;
            delete_reason?: string | null;
            /** Format: date-time */
            delete_requested_at?: string | null;
            /**
             * Format: date-time
             * @description Диска машины больше нет в каталоге.
             */
            disk_gone_at?: string | null;
            /**
             * Format: int64
             * @description Ставка часа диска: платится, пока есть диск.
             */
            disk_kopecks_per_hour: number;
            /**
             * Format: int64
             * @description Итог закончившегося окна; у живого пусто.
             */
            final_cost_kopecks?: number | null;
            /** Format: date-time */
            hard_cap_at?: string | null;
            /** Format: uuid */
            id: string;
            /** @description Номер машины у провайдера; пусто, пока машина не найдена. */
            instance_id?: string | null;
            last_error?: string | null;
            month: string;
            name: string;
            /** @description Прерываемая машина: Яндекс может остановить её в любой момент. */
            preemptible: boolean;
            prepare?: components["schemas"]["Prepare"] | null;
            /** @description Хвост вывода скрипта подготовки после сбоя. */
            prepare_output?: string | null;
            /**
             * Format: int64
             * @description Обе ставки вместе: до вызова создания у самого дорогого профиля, после — у того,
             *     которому звонили.
             */
            price_hourly_kopecks: number;
            /** @description Публичный адрес машины; пусто, пока он не выдан. */
            public_ip?: string | null;
            /** Format: date-time */
            ready_at?: string | null;
            /**
             * Format: uuid
             * @description Окно, которое это окно заменяет после прерывания.
             */
            replaces_window_id?: string | null;
            /** Format: int64 */
            reservation_kopecks: number;
            state: string;
            /**
             * Format: date-time
             * @description Машина замечена останавливающейся или остановленной.
             */
            stopped_at?: string | null;
            trigger: string;
        };
        CompactOutcome: {
            requested: {
                /** Format: uuid */
                command_id: string;
            };
        } | {
            already_requested: {
                /** Format: uuid */
                command_id: string;
            };
        };
        /**
         * @description Ход сжатия контекста, запрошенного владельцем.
         * @enum {string}
         */
        CompactionProgress: "requested" | "failed";
        /** @description Строка ленты сжатия. */
        CompactionView: {
            created_at: string;
            created_seq?: string | null;
            finished_at?: string | null;
            /** Format: uuid */
            id: string;
            /** @description `None` — сжатие ещё идёт. */
            ok?: boolean | null;
            /** Format: int64 */
            pre_tokens?: number | null;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
            trigger: string;
        };
        CompleteBody: {
            /** @description Контрольная сумма, с которой клиент завершает загрузку; другая сумма даёт конфликт. */
            sha256?: string | null;
        };
        ConfigView: {
            activity: components["schemas"]["ActivityConfigView"];
            auth: components["schemas"]["AuthView"];
            defaults: components["schemas"]["DefaultsView"];
            /**
             * @description Чем поставлен хаб (`[deployment] kind`): для `compose` PWA показывает команды
             *     обновления.
             */
            deployment: components["schemas"]["DeploymentKind"];
            limit_thresholds: components["schemas"]["LimitThresholdsView"];
            limits: components["schemas"]["LimitsView"];
            machines: components["schemas"]["MachinesView"];
            /** Format: int32 */
            schema_version: number;
            sessions: components["schemas"]["SessionsView"];
            version: string;
            ws: components["schemas"]["WsView"];
        };
        ConfigurationCheckView: {
            check: string;
            explanation: string;
            missing: string[];
            reason: string;
            required: string[];
            source: string;
            status: string;
        };
        ConfigurationHarnessView: {
            explanation: string;
            harness: string;
            installed_version?: string | null;
            latest_version?: string | null;
            min_version?: string | null;
            reason: string;
            sandbox_unavailable: boolean;
            source: string;
            status: string;
        };
        ConfigurationPreflightView: {
            checks: components["schemas"]["ConfigurationCheckView"][];
            generated_at: string;
            harnesses: components["schemas"]["ConfigurationHarnessView"][];
            read_only: boolean;
            report: string;
            source: string;
        };
        /** @description Кандидат в ответе: пара, вердикт и короткая английская причина. */
        Considered: {
            harness: string;
            model: string;
            reason: string;
            verdict: string;
        };
        /** @description Отдельный статус Console API в ленте OpenCode: не влияет на уровень поколения Go. */
        ConsoleStatus: {
            /** @description Причины сбоя Console API словами страницы. */
            description: string;
            /** @description До трёх незакрытых инцидентов Console API. */
            incidents: components["schemas"]["ProviderIncident"][];
            /** @description Уровень службы `console`; `unknown` — данных о ней нет или они устарели. */
            level: components["schemas"]["ProviderStatusLevel"];
        };
        /**
         * @description Блок содержимого ввода. Владелец присылает только `text`; блоки `attachment` хаб добавляет
         *     сам после текста при привязке готовых вложений.
         */
        ContentBlock: {
            text: string;
            /** @enum {string} */
            type: "text";
        } | {
            /** Format: uuid */
            attachment_id: string;
            image: boolean;
            mime: string;
            name: string;
            sha256: string;
            /** Format: int64 */
            size: number;
            /** @enum {string} */
            type: "attachment";
        };
        ContextInfo: {
            /** Format: int64 */
            tokens: number;
            /** Format: int64 */
            window_tokens?: number | null;
        };
        /**
         * @description Последний известный расход контекста разговора для индикатора: живое исполнение
         *     или свежий законченный ход. `None` — данных ещё нет, индикатор скрыт.
         */
        ContextSnapshot: {
            /** Format: int64 */
            tokens: number;
            /** Format: int64 */
            window_tokens?: number | null;
        };
        /** @description Настройка владельца «Продолжать после временной ошибки API»; строки нет — включена. */
        ContinuationSettings: {
            enabled: boolean;
        };
        /** @description Вид ожидания для шапки чата и событие `continuation_changed`. */
        ContinuationView: {
            /**
             * Format: int32
             * @description Сколько автоматических продолжений серии уже отправлено.
             */
            attempts: number;
            category?: string | null;
            /** @description Почему вид изменился; в снимке пусто. */
            detail?: string | null;
            /** @description Срок в RFC 3339; `None` — продолжение не ждёт. */
            due_at?: string | null;
            /** Format: uuid */
            session_id: string;
            /**
             * @description `pending` — задание ждёт срока, `exhausted` — три продолжения подряд не помогли,
             *     `idle` — ждать нечего.
             */
            state: string;
        };
        ContinueOutcome: {
            remaining: components["schemas"]["PauseReason"][];
            removed: components["schemas"]["PauseReason"][];
        };
        ConversationDetail: components["schemas"]["AttributeView"] & {
            active_rewind?: components["schemas"]["ActiveRewindView"] | null;
            activity: components["schemas"]["ActivityView"];
            /** @description Начало продолженной истории Claude Code; тихая первая строка ленты. */
            continued_from_at?: string | null;
            crunch: components["schemas"]["CrunchDetail"];
            effort: string;
            execution?: components["schemas"]["LiveExecutionView"] | null;
            /** @description Назначенная публичная подписка Go; пусто у прежнего пути. */
            go_account?: string | null;
            /** @description Воркер уже подтвердил старт назначенной подписки. */
            go_confirmed?: boolean;
            holds: components["schemas"]["HoldView"][];
            last_activity_at?: string | null;
            /** @description Последний снимок подключённых MCP-серверов CLI; `null` — CLI не сообщал. */
            mcp_servers?: unknown;
            /** @description Лексический и канонический домены разошлись: память сессии выключена. */
            memory_conflict?: boolean;
            /** @description Домен общей памяти сессии (`work` или `personal`); `None` — у сессии нет памяти. */
            memory_domain?: string | null;
            /** @description Проект памяти: канонический рабочий каталог запуска. */
            memory_project?: string | null;
            model: string;
            model_change?: components["schemas"]["PreviousResolution"] | null;
            /**
             * @description Конкретная модель за псевдонимом `model` (`fable[1m]` → `claude-fable-5-2`): из ходов
             *     сессии, до первого хода на этой модели — последнее наблюдение на машине; `None` — неизвестно.
             */
            model_resolved?: string | null;
            permission_mode: string;
            queue: components["schemas"]["QueueView"];
            /** @description Решение маршрута, выбравшее исполнителя; `None` — запуск без маршрута. */
            routing?: unknown;
            settings: components["schemas"]["SettingsView"];
            /** @description Свежий перефорк копии после первого старта: тихая строка «Начато заново…». */
            side_fresh_at?: string | null;
            snoozed_until?: string | null;
            /** @description Принятый ход записан: следующий запуск продолжит беседу, а не начнёт новую. */
            turn_recorded: boolean;
            /** Format: int32 */
            unread_count: number;
        };
        ConversationSnapshot: {
            /** @description Взведённые и недавние завершившиеся будильники разговора. */
            alarms: components["schemas"]["AlarmView"][];
            background: components["schemas"]["BackgroundTaskView"][];
            context?: components["schemas"]["ContextSnapshot"] | null;
            continuation?: components["schemas"]["ContinuationView"] | null;
            detail: components["schemas"]["ConversationDetail"];
            draft?: components["schemas"]["DraftView"] | null;
            goal?: components["schemas"]["GoalView"] | null;
            history: components["schemas"]["HistoryPage"];
            /** @description Незавершённые задачи на месте этого разговора: короткая сводка для шапки чата. */
            jobs: components["schemas"]["SessionJobsView"];
            nudge?: components["schemas"]["NudgeRuleView"] | null;
            nudge_events: components["schemas"]["NudgeEventView"][];
            /** @description Незавершённые запросы по времени создания: открытые, с сохранённым и с передаваемым агенту решением. */
            open_requests: components["schemas"]["RequestView"][];
            prompt_suggestion?: components["schemas"]["PromptSuggestionView"] | null;
            queue: components["schemas"]["SnapshotQueueView"];
            /** @description Открытые карточки рутин: отчёт собирается, готов или не собран. Не ввод и не блок ленты. */
            routine_reports: components["schemas"]["RoutineReportView"][];
            scheduled: components["schemas"]["ScheduledMessage"][];
            /** @description Очередь запусков этого разговора: ожидающие и недавно завершённые. */
            spawn_queue: components["schemas"]["QueueItemView"][];
            /** @description Списки задач агента по дорожкам, основной агент первым. */
            todos: components["schemas"]["TodoListView"][];
        };
        Counts: {
            /** Format: int64 */
            all: number;
            /** Format: int64 */
            archived: number;
            groups: components["schemas"]["GroupCount"][];
            /** Format: int64 */
            pinned: number;
            /** Format: int64 */
            trashed: number;
        };
        CreateBody: {
            branch_from?: components["schemas"]["BranchFrom"] | null;
            color?: string | null;
            crunch?: components["schemas"]["CrunchSetting"];
            effort?: string | null;
            go_intent?: components["schemas"]["GoIntentInput"] | null;
            group_ids?: string[];
            /** @description `harness`, `model` и `effort` обязательны без `route` и запрещены с ним. */
            harness?: string | null;
            instruction_profile?: string | null;
            /** Format: uuid */
            machine_id: string;
            model?: string | null;
            permission_mode?: string | null;
            /** @description Продолжить готовую историю Claude Code: только её идентификатор. */
            resume_native_id?: string | null;
            route?: components["schemas"]["RouteChoice"] | null;
            start?: boolean;
            title?: string | null;
            workdir: string;
        };
        CreateMemoryBody: {
            body: string;
            /** @description Обязателен: `work` или `personal`. */
            domain?: string | null;
            /** @description Сохранить, даже если текст похож на секрет. */
            force_secret_warning?: boolean | null;
            kind: string;
            /** @description `domain` или `project`; для `project` нужен `project`. */
            level: string;
            /** @description Канонический каталог проекта для записи уровня проекта. */
            project?: string | null;
            subject: string;
            valid_until?: string | null;
        };
        CreateRewind: {
            /** @description `head_seq` предпросмотра. */
            expected_head_seq: string;
            /** Format: uuid */
            input_id: string;
        };
        CreateSnippetBody: {
            body: string;
            /** Format: int32 */
            position?: number | null;
            project_key?: string;
            scope: string;
            title: string;
        };
        Created: {
            /** Format: uuid */
            conversation_id: string;
            execution?: components["schemas"]["StartedExecution"] | null;
            /** @description Назначенная публичная подписка Go; пусто у прежнего пути. */
            go_account?: string | null;
            /** @description Воркер уже подтвердил старт назначенной подписки. */
            go_confirmed?: boolean;
        };
        CreatedAttachment: components["schemas"]["AttachmentRecord"] & {
            upload: components["schemas"]["UploadOffer"];
        };
        CredentialView: {
            /** @description Конец входа провайдера на машине. */
            expires_at: string;
            /** @description Когда машина сообщила дату: по ней видно, что вход обновили. */
            observed_at: string;
            provider: string;
        };
        /** @description Сбросы лимитов провайдера с самой свежей машины владельца. */
        CreditsView: {
            observed_at: string;
            /**
             * Format: int32
             * @description Сколько сбросов доступно; `null` — провайдер их ещё не называл.
             */
            reset_count?: number | null;
            /** @description Список может быть короче счёта: провайдер называет не все. */
            resets: components["schemas"]["ResetView"][];
        };
        CrunchDetail: {
            enabled: boolean;
            reserve_override_until?: string | null;
            resume_pending: boolean;
            resume_text?: string | null;
        };
        CrunchSetting: {
            enabled: boolean;
            resume_text?: string | null;
        };
        CrunchView: {
            enabled: boolean;
        };
        /**
         * @description Точность показаний провайдера. `estimated` приходит от CodexBar, когда он считает
         *     расход по локальным журналам, а не по данным провайдера.
         * @enum {string}
         */
        DataConfidence: "exact" | "estimated";
        /** @description Решение маршрута: выбранная пара и полный разбор кандидатов. */
        Decision: {
            considered: components["schemas"]["Considered"][];
            effort: string;
            /**
             * Format: int64
             * @description Ожидаемая длительность задачи, по которой считался прогноз лимита.
             */
            expected_minutes?: number;
            /** @description Назначенная подписка Go (публичное имя); у прежнего пути пусто. */
            go_account?: string | null;
            /** @description Основание выбора пары Go: `explicit`, `auto_paid` или `auto_free`. */
            go_basis?: string | null;
            /** @description Намерение выбранной пары Go: `explicit` или `auto`. */
            go_intent?: string | null;
            /** @description Вид тарификации выбранной пары Go: `paid` или `free`. */
            go_pricing?: string | null;
            harness: string;
            level?: string | null;
            model: string;
            nudge: unknown;
            /** Format: int64 */
            policy_revision: number;
            preset?: string | null;
            task_type: string;
            /** Format: int64 */
            watchdog_minutes?: number | null;
        };
        DecisionAnswer: string | string[];
        /** @enum {string} */
        DecisionBehavior: "allow" | "deny";
        DecisionBody: {
            behavior: components["schemas"]["DecisionBehavior"];
            /** @enum {string} */
            kind: "permission";
            message?: string | null;
        } | {
            answers: {
                [key: string]: components["schemas"]["DecisionAnswer"];
            };
            /** @enum {string} */
            kind: "question";
        };
        DecisionOutcomeView: {
            decision: components["schemas"]["DecisionBody"];
            /** Format: uuid */
            request_id: string;
            state: string;
            /** Format: uuid */
            winner_decision_id: string;
        };
        DefaultsView: {
            crunch_resume_text: string;
        };
        DelegationNode: {
            /** Format: uuid */
            block_id: string;
            /** Format: date-time */
            finished_at?: string | null;
            /** Format: uuid */
            parent_block_id?: string | null;
            /** Format: date-time */
            started_at: string;
            state: string;
            subagent?: components["schemas"]["SubagentRef"] | null;
            task?: string | null;
            tool_name?: string | null;
        };
        /** @enum {string} */
        DeleteRequested: "not_found" | "canceled" | "not_yet" | "deleting" | "already_ended";
        DeleteWindowResult: {
            /**
             * @description Что случилось с окном: `deleting` (раннер отозван, машина удаляется), `canceled`
             *     (машина ещё не создавалась), `not_yet` (создание вызвано, машины в списках нет),
             *     `already_ended`.
             */
            outcome: components["schemas"]["DeleteRequested"];
            window: components["schemas"]["CloudWindowView"];
        };
        /**
         * @description Чем поставлен хаб: PWA подбирает по этому способ обновления.
         * @enum {string}
         */
        DeploymentKind: "compose" | "installer" | "manual";
        DiagnosticsCapabilitiesView: {
            explanation: string;
            explicit_empty: boolean;
            filtered: boolean;
            items: string[];
            reported_at?: string | null;
            source: string;
        };
        DiagnosticsChronologyItem: {
            certainty: string;
            code: string;
            /** Format: int64 */
            delay_ms?: number | null;
            explanation: string;
            inference?: string | null;
            kind: string;
            late: boolean;
            observed_at?: string | null;
            /** Format: int64 */
            observed_at_ms?: number | null;
            /** Format: int64 */
            occurrences?: number | null;
            reason?: string | null;
            received_at?: string | null;
            source: string;
        };
        DiagnosticsChronologyView: {
            items: components["schemas"]["DiagnosticsChronologyItem"][];
            next_cursor?: string | null;
            source: string;
        };
        DiagnosticsComponentView: {
            id: string;
            installed_version?: string | null;
            latest_version?: string | null;
            min_version?: string | null;
            sandbox_unavailable: boolean;
            source: string;
            status: string;
        };
        DiagnosticsConnectionView: {
            availability: string;
            availability_at?: string | null;
            availability_source: string;
            /** Format: int64 */
            coverage_lost: number;
            explanation: string;
            last_observed_disconnect_at?: string | null;
            live_presence: string;
            live_source: string;
            /** Format: int64 */
            observed_closes: number;
            /** Format: int64 */
            observed_opens: number;
            /** Format: int64 */
            open_episodes: number;
            role: string;
        };
        DiagnosticsCursorView: {
            current: boolean;
            last_accepted: boolean;
            /** Format: int64 */
            last_seq: number;
            /** Format: int64 */
            lost: number;
        };
        DiagnosticsExcerptView: {
            code: string;
            explanation: string;
            last_received_at?: string | null;
            /** Format: int64 */
            late_occurrences: number;
            /** Format: int64 */
            occurrences: number;
        };
        DiagnosticsHeartbeatView: {
            /** Format: int64 */
            age_ms?: number | null;
            certainty: string;
            explanation: string;
            source: string;
        };
        DiagnosticsJournalStopView: {
            certainty: string;
            explanation: string;
            journal: string;
            reason: string;
            /** Format: int64 */
            seq?: number | null;
            stopped_at: string;
        };
        DiagnosticsJournalView: {
            /** Format: int64 */
            committed_seq?: number | null;
            explanation: string;
            /** Format: int64 */
            lag?: number | null;
            source: string;
            state: string;
            updated_at?: string | null;
        };
        DiagnosticsJournalsView: {
            cj: components["schemas"]["DiagnosticsJournalView"];
            sessions: components["schemas"]["DiagnosticsSessionJournalsView"];
            stops: components["schemas"]["DiagnosticsJournalStopView"][];
            stops_truncated: boolean;
        };
        DiagnosticsMachineView: {
            /** Format: uuid */
            id: string;
            role: string;
        };
        DiagnosticsMetricsView: {
            explanation: string;
            invalidated: boolean;
            /** Format: int64 */
            observed_age_ms?: number | null;
            observed_at?: string | null;
            /** Format: int64 */
            received_age_ms?: number | null;
            received_at?: string | null;
            source: string;
            stale: boolean;
            /** Format: int64 */
            stale_after_ms: number;
            state: string;
        };
        DiagnosticsSessionJournalsView: {
            /** Format: int64 */
            closed: number;
            /** Format: int64 */
            discarded: number;
            /** Format: int64 */
            open: number;
        };
        DiagnosticsSyncView: {
            explanation: string;
            /** Format: int64 */
            gap_occurrences: number;
            /** Format: int64 */
            lag?: number | null;
            /** Format: int64 */
            lost_current: number;
            /** Format: int64 */
            lost_total: number;
            source: string;
            sources: components["schemas"]["DiagnosticsCursorView"][];
            sources_truncated: boolean;
            /** Format: int64 */
            window_days: number;
        };
        DiagnosticsVersionView: {
            explanation: string;
            reported_at?: string | null;
            source: string;
            value?: string | null;
        };
        DiagnosticsVersionsView: {
            components: components["schemas"]["DiagnosticsComponentView"][];
            components_source: string;
            hub: string;
            worker: components["schemas"]["DiagnosticsVersionView"];
        };
        /** @description Состояние службы распознавания речи для кнопки микрофона. */
        DictationStatus: {
            /** @description Можно начинать диктовку: включена в конфигурации и служба здорова. */
            available: boolean;
            engine: string | null;
            mode: string | null;
            /** @description Почему недоступна: `disabled`, `no_service` или `unhealthy`. */
            reason: string | null;
        };
        DirectConsumerView: {
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
        };
        DirectPollView: {
            /** @description Машины и харнессы, объявленные доступными для пары. */
            consumers: components["schemas"]["DirectConsumerView"][];
            /** @description Время получения ответа воркером (`fetched_at`) и хабом (`received_at`). */
            fetched_at?: string | null;
            /** @description Есть незавершённая попытка опроса. */
            in_flight: boolean;
            last_failure?: components["schemas"]["GoPollFailureView"] | null;
            last_failure_at?: string | null;
            /**
             * Format: uuid
             * @description Машина, назначенная опросчиком пары; `null` — источник ещё не назначен.
             */
            poller_machine_id?: string | null;
            poller_machine_name?: string | null;
            received_at?: string | null;
            /** Format: int32 */
            retry_after_seconds?: number | null;
            /** @description Время начала запроса последнего успешного опроса по часам хаба. */
            started_at?: string | null;
        };
        DiskView: {
            /** Format: int64 */
            free_bytes: number;
            label: string;
            /** Format: int64 */
            total_bytes: number;
        };
        DraftView: {
            attachment_ids: string[];
            /** Format: int64 */
            revision: number;
            text: string;
            updated_at?: string | null;
        };
        EditInputBody: {
            attachment_ids?: string[];
            /** Format: int64 */
            expected_revision: number;
            text: string;
        };
        EditInputOutcome: {
            /** Format: uuid */
            input_id: string;
            /** Format: int64 */
            revision: number;
        };
        EffectiveSettings: {
            effort: string;
            instruction_preset: components["schemas"]["AppliedPreset"];
            instruction_profile: string;
            model: string;
            permission_mode: string;
        };
        /** @description Состояние эпизода для карточки PWA и API её кнопок. */
        EpisodeView: {
            /** Format: uuid */
            episode_id: string;
            /** @description `open`: карточка действует; иначе причина, по которой она закрыта. */
            state: string;
        };
        ErrorBody: {
            code: components["schemas"]["ErrorCode"];
            /** Format: uuid */
            correlation_id: string;
            details?: components["schemas"]["ErrorDetails"];
            message: string;
            retry: components["schemas"]["Retry"];
            scope: components["schemas"]["ErrorScope"];
        };
        /** @enum {string} */
        ErrorCode: "unauthenticated" | "invalid_credentials" | "too_many_attempts" | "session_revoked" | "session_expired" | "reauth_required" | "wrong_password" | "qr_expired" | "qr_approvals_exhausted" | "passkey_rejected" | "no_passkeys" | "passkeys_unavailable" | "origin_rejected" | "invalid_request" | "invalid_offset" | "not_found" | "method_not_allowed" | "idempotency_conflict" | "draft_revision_conflict" | "stale_revision" | "decision_conflict" | "request_not_open" | "decision_invalid" | "cloud_hours_out_of_range" | "resource_limit" | "not_implemented" | "too_many_requests" | "db_unavailable" | "internal" | "queue_full" | "conversation_closed" | "execution_already_live" | "invalid_state" | "not_pending" | "schedule_time_out_of_range" | "too_many_scheduled" | "schedule_invalid" | "schedule_revision_conflict" | "machine_not_found" | "machine_unavailable" | "machine_is_runner" | "machine_not_pending" | "ca_unavailable" | "enroll_endpoint_missing" | "system_conversation" | "machine_offline" | "changed_on_disk" | "too_large" | "invalid_encoding" | "symlink" | "not_regular" | "outside_root" | "parent_missing" | "create_not_allowed" | "session_not_running" | "not_open" | "not_delivered" | "limit" | "capability_missing" | "limits_mismatch" | "harness_unknown" | "harness_auth_required" | "model_unknown" | "model_not_in_catalog" | "effort_not_allowed" | "permission_mode_unknown" | "codex_sandbox_unavailable" | "settings_midsession_unsupported" | "profile_unknown" | "workdir_not_allowed" | "resume_harness_unsupported" | "group_not_found" | "group_name_taken" | "archive_active" | "conversation_deleted" | "conversation_live" | "attachment_not_ready" | "attachment_not_uploadable" | "attachment_unsupported" | "attachment_unavailable" | "offset_mismatch" | "upload_in_progress" | "checksum_mismatch" | "attachment_conflict" | "preset_not_found" | "preset_builtin" | "preset_revision_conflict" | "preset_title_taken" | "preset_limit_reached" | "preset_invalid" | "message_snippet_not_found" | "message_snippet_revision_conflict" | "message_snippet_title_taken" | "message_snippet_limit_reached" | "message_snippet_invalid" | "spawn_whitelist_invalid" | "limit_settings_invalid" | "limit_sources_invalid" | "limit_sources_conflict" | "go_accounts_invalid" | "go_accounts_conflict" | "provider_billing_invalid" | "routing_policy_invalid" | "routing_policy_conflict" | "task_type_unknown" | "no_executor_available" | "machine_busy" | "not_delegated" | "worktree_removed" | "worktree_not_removed" | "too_many_terms" | "term_empty" | "term_too_long" | "duplicate_term" | "version_conflict" | "looks_like_secret" | "subject_exists" | "domain_full" | "bad_level" | "not_latest" | "not_enabled" | "unavailable" | "running" | "half_updated" | "downgrade_refused" | "unknown_release" | "no_restore" | "environment_mismatch" | "low_disk" | "verify_failed" | "file_dropped" | "prepare_timeout" | "updater_rejected" | "benchmarks_refresh_too_soon" | "benchmarks_budget_low" | "benchmarks_disabled";
        /** @description Детали ответа владельцу; содержимое решения не должно попадать в журналы ошибок. */
        ErrorDetails: {
            /** @description Разбор кандидатов маршрута (`no_executor_available`): не текст в `reason`. */
            candidates?: components["schemas"]["Considered"][];
            /** @description Класс находки детектора секретов (`looks_like_secret`); значение не возвращается. */
            class?: string;
            /** @description Текущий отпечаток файла (`changed_on_disk`). */
            current_digest?: string;
            /**
             * Format: int64
             * @description Текущая версия пресета (`preset_revision_conflict`).
             */
            current_revision?: number;
            current_state?: string;
            /**
             * Format: int32
             * @description Текущая версия записи памяти (`version_conflict`).
             */
            current_version?: number;
            /** @description Подробность отказа обновлялки: имена сервисов, файлов и переменных, без значений. */
            detail?: string;
            /** @description Актуальный общий черновик (`draft_revision_conflict`). */
            draft?: components["schemas"]["DraftView"];
            /**
             * Format: uuid
             * @description Запись, которая уже держит тему (`subject_exists`).
             */
            existing_id?: string;
            /**
             * Format: int32
             * @description Версия записи, которая уже держит тему (`subject_exists`).
             */
            existing_version?: number;
            /** @description Поле запроса, которое не прошло проверку (`preset_invalid`). */
            field?: string;
            /**
             * Format: int32
             * @description Предел записей домена (`domain_full`).
             */
            limit?: number;
            /** @description Машина отказа `model_not_in_catalog`. */
            machine?: string;
            /** @description Модель отказа `model_not_in_catalog`. */
            model?: string;
            /**
             * Format: date-time
             * @description Ближайший сброс лимита провайдера (`no_executor_available`) или квоты
             *     Artificial Analysis (`benchmarks_budget_low`).
             */
            nearest_reset?: string;
            question_id?: string;
            reason?: components["schemas"]["ErrorReason"];
            reasons?: components["schemas"]["ArchiveReason"][];
            /**
             * Format: int64
             * @description Через сколько секунд повторить попытку входа (`too_many_attempts`).
             */
            retry_after_seconds?: number;
            /**
             * Format: date-time
             * @description Когда ручное обновление снова разрешено (`benchmarks_refresh_too_soon`).
             */
            retry_at?: string;
            /** @description Отказ «Запустить сейчас» (`spawn_refused`): код, сообщение и состояние элемента. */
            spawn_refusal?: components["schemas"]["SpawnRefusal"];
            /** @description Нарушенные пороги стража машины (`machine_busy`). */
            violations?: string[];
            winner_decision?: components["schemas"]["DecisionBody"];
        };
        ErrorEnvelope: {
            error: components["schemas"]["ErrorBody"];
        };
        /** @enum {string} */
        ErrorReason: "closed_without_decision" | "generation_advanced" | "invalid_idempotency_key" | "input_not_queued" | "native_input_immutable" | "no_running_turn" | "hung_episode_resolved" | "request_open" | "compacting" | "unsupported_harness" | "named_conversation" | "capability_missing" | "revision_conflict" | "steer_in_flight" | "empty_content" | "content_too_long" | "objective_required" | "objective_invalid" | "objective_unexpected" | "budget_invalid" | "attachment_unavailable" | "attachment_not_ready" | "attachment_not_found" | "run_in_progress" | "no_live_execution" | "conversation_closed" | "nul_character" | "spawn_refused" | "side_of_side" | "side_not_started" | "side_parent_busy" | "branch_side_chat" | "branch_not_owner_input" | "branch_input_not_delivered" | "branch_input_rewound" | "rewind_retiring" | "rewind_unseeded" | "command_in_flight" | "side_chat" | "not_owner_input" | "not_delivered" | "input_rewound" | "steer_into_foreign_turn" | "turn_running" | "queue_not_empty" | "unconfirmed_delivery" | "compaction_open" | "rewind_unresolved" | "secret_request_open" | "background_work" | "not_startable" | "rewind_stale" | "rewind_dispatched" | "logout" | "owner" | "others" | "password_changed" | "idle" | "server" | "limit" | "cascade" | "go_binding_conflict" | "go_declaration_changed" | "go_pair_conflict" | "go_policy_refused" | "go_quota_blocked" | "go_rotation_blocked" | "go_pricing_unavailable" | "go_model_not_declared" | "go_intent_mismatch" | "go_branch_unsupported" | "go_side_unsupported";
        /** @enum {string} */
        ErrorScope: "browser" | "auth" | "hub_db" | "delivery" | "worker_disk" | "cli_start" | "adapter_protocol" | "agent_service";
        Evidence: {
            /** Format: int32 */
            background_work?: number | null;
            /** @enum {string} */
            kind: "idle";
            /** Format: date-time */
            last_turn_at?: string | null;
            /**
             * @description Жив ли процесс CLI, пока сессия ждёт сообщения: `false` — исполнения нет или
             *     процесс умер, `true` — свежая телеметрия машины видит его живым. Без телеметрии
             *     (старый воркер, устаревшие метрики) поле не пишется: клиент судит по-старому.
             */
            process_alive?: boolean | null;
        } | {
            /** @enum {string} */
            kind: "working";
            lease_wait?: components["schemas"]["LeaseWait"] | null;
            phase: string;
            /** Format: date-time */
            phase_since?: string | null;
            retry?: components["schemas"]["RetryEvidence"] | null;
            summary?: string | null;
            tool_name?: string | null;
        } | {
            /** @enum {string} */
            kind: "waiting_for_user";
            phase: string;
            question?: string | null;
        } | {
            cpu_busy?: boolean | null;
            /**
             * @description Зависание в генерации: живой процесс, пустое дерево, холостой CPU и долгое
             *     молчание. Старым клиентам поле не пишется, они читают ordinary `stalled`.
             */
            hung?: boolean | null;
            /** @enum {string} */
            kind: "stalled";
            /** Format: date-time */
            last_event_at: string;
            link: string;
            phase: string;
            process_alive?: boolean | null;
        } | {
            /** @enum {string} */
            kind: "quota_paused";
            /** @description Не пусто: исчерпан бесплатный лимит провайдера моделей, а не окно подписки; модель, упёршаяся в него. */
            model?: string | null;
            provider?: string | null;
            reason: string;
            /** Format: date-time */
            until?: string | null;
            window?: string | null;
        } | {
            /** @enum {string} */
            kind: "failed";
            reason: string;
        } | {
            /** @enum {string} */
            kind: "stopped";
            outcome: string;
        };
        ExplicitExecutor: {
            effort: string;
            harness: string;
            model: string;
        };
        /** @description Файл, который агент отдал владельцу, в моделях чтения блока. */
        FileView: {
            /** Format: uuid */
            attachment_id: string;
            /** Format: int32 */
            height?: number | null;
            mime: string;
            name: string;
            note: string;
            /** Format: int64 */
            size: number;
            title: string;
            /** Format: int32 */
            width?: number | null;
        };
        /** @description Прогноз окна: средний и недавний темп, ожидаемое исчерпание. */
        ForecastView: {
            /** @description Исчерпание наступит раньше сброса окна. */
            before_reset: boolean;
            /** @description Когда окно кончится при среднем темпе; `null`, если темп нулевой. */
            exhausts_at?: string | null;
            /**
             * Format: int64
             * @description Средний темп по приросту расхода между снимками окна, промилле в час.
             */
            rate_permille_per_hour: number;
            /**
             * Format: int64
             * @description Темп за последний час (пятичасовое окно) или шесть часов (неделя, месяц).
             */
            recent_rate_permille_per_hour?: number | null;
        };
        FreshView: {
            /** Format: date-time */
            fresh_until: string;
        };
        GitCommit: {
            sha: string;
            subject: string;
        };
        /** @description Что поменялось в git за ход сообщения и позже. Откат этого не отменяет. */
        GitSummary: {
            commits: components["schemas"]["GitCommit"][];
            /** Format: int64 */
            files_count: number;
            /** @description У какого-то хода фактов нет или они обрезаны. */
            partial: boolean;
        };
        GoAccountBlockerView: {
            code: string;
            harness?: string | null;
            /** Format: uuid */
            machine_id?: string | null;
            message: string;
        };
        /** @enum {string} */
        GoAccountEvidenceView: "none" | "trial" | "published";
        GoAccountPermissionsBody: {
            auto_enabled: boolean;
            /** Format: int64 */
            base_revision: number;
            delegates_allowed: boolean;
        };
        GoAccountPermissionsView: {
            auto_enabled: boolean;
            delegates_allowed: boolean;
            /** Format: int64 */
            revision: number;
        };
        GoAccountPollView: {
            /**
             * Format: int64
             * @description Возраст последнего успешного снимка по часам хаба, секунды.
             */
            age_seconds?: number | null;
            fetched_at?: string | null;
            in_flight: boolean;
            last_failure?: components["schemas"]["GoPollFailureView"] | null;
            last_failure_at?: string | null;
            last_good_retained: boolean;
            received_at?: string | null;
            /** Format: int32 */
            retry_after_seconds?: number | null;
            started_at?: string | null;
        };
        /** @enum {string} */
        GoAccountStatus: "ready" | "conflicted" | "missing" | "stale";
        GoAccountView: {
            account: string;
            blockers: components["schemas"]["GoAccountBlockerView"][];
            consumers: components["schemas"]["GoConsumerView"][];
            evidence: components["schemas"]["GoAccountEvidenceView"];
            legacy_scopes: components["schemas"]["GoLegacyScopeView"][];
            lifecycle: components["schemas"]["GoPairLifecycleView"];
            permissions: components["schemas"]["GoAccountPermissionsView"];
            poll: components["schemas"]["GoAccountPollView"];
            sources: components["schemas"]["GoDeclaredSourceView"][];
            status: components["schemas"]["GoAccountStatus"];
            windows?: components["schemas"]["GoAccountWindowsView"] | null;
        };
        GoAccountWindowsView: {
            five_hour?: components["schemas"]["GoWindowView"] | null;
            monthly?: components["schemas"]["GoWindowView"] | null;
            weekly?: components["schemas"]["GoWindowView"] | null;
        };
        GoAccountsView: {
            accounts: components["schemas"]["GoAccountView"][];
            legacy_polling?: components["schemas"]["GoLegacyPolling"] | null;
            /** @description Только GET при открытом выпускном рубильнике нативного запуска. */
            native_choices?: components["schemas"]["GoNativeChoice"][] | null;
            /** @description Предпросмотры профилей и сохранённые решения доступны только владельцу. */
            native_pairs?: components["schemas"]["GoNativePairView"][] | null;
            /** @description Хаб принимает явное создание по отдельному маршруту при открытом рубильнике. */
            native_start_available?: boolean | null;
            notice: string;
            turn_cost: components["schemas"]["GoTurnCostView"];
        };
        GoCatalogExpectationView: {
            /** Format: int64 */
            generation: number;
            harness: string;
        };
        GoConsumerView: {
            /** Format: int64 */
            account_revision: number;
            /** Format: uuid */
            binding_revision: string;
            /** Format: int64 */
            catalog_generation: number;
            catalog_state: string;
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
            models: components["schemas"]["GoModelEffortView"][];
            /** Format: uuid */
            profile_id: string;
        };
        GoConversionAffectedChatView: {
            /** Format: uuid */
            conversation_id: string;
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name?: string | null;
            model: string;
            title: string;
        };
        GoConversionAffectedRuleView: {
            group_kind: string;
            harness: string;
            /** Format: uuid */
            machine_id: string;
            provider_group: string;
            /** Format: int64 */
            revision: number;
            target_account?: string | null;
            target_kind: string;
            target_subscription?: string | null;
        };
        GoConversionAffectedScheduleView: {
            enabled: boolean;
            name: string;
            /** Format: int64 */
            revision: number;
            /** Format: uuid */
            schedule_id: string;
        };
        GoConversionAffectedView: {
            chats: components["schemas"]["GoConversionAffectedChatView"][];
            rules: components["schemas"]["GoConversionAffectedRuleView"][];
            schedules: components["schemas"]["GoConversionAffectedScheduleView"][];
        };
        GoConversionConfirmBody: {
            account: string;
            /** Format: uuid */
            confirmation_id: string;
            expected: components["schemas"]["GoConversionExpectedView"];
            kind: components["schemas"]["GoConversionKind"];
            preview_id: string;
            same_subscription?: boolean;
        };
        GoConversionExpectedView: {
            launches: components["schemas"]["GoCatalogExpectationView"][];
            legacy_scopes: components["schemas"]["GoLegacyScopeView"][];
            lifecycle_updated_at?: string | null;
            /** Format: int64 */
            permission_revision: number;
            /** Format: uuid */
            polling_machine_id: string;
            /** Format: int64 */
            snapshot_attempt?: number | null;
            snapshot_hub_started_at?: string | null;
            /** Format: int64 */
            source_account_revision?: number | null;
            /** Format: uuid */
            source_binding_revision?: string | null;
            /** Format: uuid */
            source_profile_id?: string | null;
            /** Format: int64 */
            turn_cost_revision: number;
        };
        /** @enum {string} */
        GoConversionKind: "fresh" | "conversion" | "recovery";
        GoConversionPreviewBody: {
            account: string;
            kind: components["schemas"]["GoConversionKind"];
            legacy_scopes?: components["schemas"]["GoLegacyScopeView"][];
            /** Format: uuid */
            polling_machine_id: string;
        };
        GoConversionPreviewView: {
            account: string;
            affected: components["schemas"]["GoConversionAffectedView"];
            blockers: components["schemas"]["GoAccountBlockerView"][];
            /** Format: uuid */
            confirmation_id: string;
            expected: components["schemas"]["GoConversionExpectedView"];
            kind: components["schemas"]["GoConversionKind"];
            legacy_scopes: components["schemas"]["GoLegacyScopeView"][];
            notice: string;
            /** Format: uuid */
            polling_machine_id: string;
            polling_machine_name?: string | null;
            preview_id: string;
            required_legacy_scopes: components["schemas"]["GoLegacyScopeView"][];
            status: components["schemas"]["GoAccountStatus"];
        };
        GoDeclaredSourceView: {
            /** Format: int64 */
            account_revision: number;
            /** Format: uuid */
            binding_revision: string;
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
            /** Format: uuid */
            profile_id: string;
            source_state: string;
        };
        GoIntentInput: {
            account?: string | null;
            kind: components["schemas"]["GoIntentKind"];
        };
        /** @enum {string} */
        GoIntentKind: "explicit" | "auto";
        /** @enum {string} */
        GoLegacyAction: "begin" | "confirm_extinction";
        GoLegacyDecision: {
            action: components["schemas"]["GoLegacyAction"];
            /** Format: uuid */
            machine_id: string;
            revision: string;
        };
        GoLegacyMachine: {
            accounts: string[];
            /** Format: uuid */
            challenge?: string | null;
            closed: boolean;
            expires_at?: string | null;
            /** Format: uuid */
            machine_id: string;
            name?: string | null;
            preview?: string | null;
            status: string;
            unknown_addresses: boolean;
        };
        GoLegacyPolling: {
            admission_closed: boolean;
            admission_machines: string[];
            machines: components["schemas"]["GoLegacyMachine"][];
        };
        GoLegacyScopeView: {
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name?: string | null;
        };
        GoModelEffortView: {
            default_effort: string;
            efforts: string[];
            model: string;
        };
        GoNativeChoice: {
            effort: string;
            harness: string;
            /** @description Публичная метка подписки из обзора лимитов. */
            label: string;
            /** Format: uuid */
            machine_id: string;
            model: string;
            /** @description Согласие на Авто для собственных чатов. Без этого поля доступ закрыт. */
            owner_auto_allowed?: boolean;
            /** @description Ссылка для сверки выбора. Не даёт права запустить профиль. */
            revision?: string | null;
            status: components["schemas"]["GoNativeChoiceStatus"];
        };
        /** @enum {string} */
        GoNativeChoiceStatus: "unsupported" | "source_unavailable" | "unapproved" | "awaiting_measurement" | "measured" | "known_free";
        /** @enum {string} */
        GoNativePairAction: "confirm" | "disable" | "grant" | "revoke" | "grant_owner_auto" | "revoke_owner_auto" | "grant_delegate_auto" | "revoke_delegate_auto";
        GoNativePairDecision: {
            action: components["schemas"]["GoNativePairAction"];
            revision: string;
        };
        GoNativePairView: {
            /** Format: int64 */
            account_revision: number;
            approved: boolean;
            delegate_auto_allowed?: boolean;
            delegates_allowed: boolean;
            /** Format: int64 */
            delegation_revision: number;
            /** Format: int64 */
            generation: number;
            harness: string;
            /** @description Для подтверждения или выдачи разрешения. Не означает допуск к оплате. */
            live_revision?: string | null;
            machine_name: string;
            owner_auto_allowed?: boolean;
            profile: string;
            /** @description Для отзыва или отключения сохранённого решения. */
            revision: string;
            usage_source: string;
        };
        /** @enum {string} */
        GoPairLifecycleMode: "legacy" | "named";
        GoPairLifecycleView: {
            converted_at?: string | null;
            mode: components["schemas"]["GoPairLifecycleMode"];
            origin?: string | null;
            /** Format: uuid */
            polling_machine_id?: string | null;
            polling_machine_name?: string | null;
            updated_at?: string | null;
        };
        /** @enum {string} */
        GoPollFailureView: "no_key" | "unauthorized" | "access_not_confirmed" | "rate_limited" | "unavailable" | "invalid_response" | "binding_conflict";
        GoRemainingWindow: {
            /** @description Замер устарел по настройке хаба или его срок сброса уже прошёл. */
            historical: boolean;
            /** Format: int32 */
            remaining_percent: number;
            /** @description Срок сброса этого замера, UTC. */
            resets_at: string;
            status: components["schemas"]["GoWindowStatusView"];
        };
        /** @enum {string} */
        GoSubscriptionHarness: "opencode" | "pi";
        GoSubscriptionReading: {
            /** @description Публичная метка строки лимитов. */
            account: string;
            /** Format: int64 */
            age_seconds: number | null;
            five_hour: components["schemas"]["GoRemainingWindow"] | null;
            /** @description Объявленные потребители, в порядке имён харнессов. */
            harnesses: components["schemas"]["GoSubscriptionHarness"][];
            last_failure: components["schemas"]["GoPollFailureView"] | null;
            last_failure_at: string | null;
            last_good_retained: boolean;
            monthly: components["schemas"]["GoRemainingWindow"] | null;
            /** @description Начало замера на хабе, UTC. */
            observed_at: string | null;
            /** @description Есть единственный текущий назначенный источник в состоянии ready. */
            source_available: boolean;
            weekly: components["schemas"]["GoRemainingWindow"] | null;
        };
        GoTurnCostBody: {
            /** Format: int64 */
            base_revision: number;
            /** Format: int32 */
            turn_cost: number;
        };
        GoTurnCostView: {
            /** Format: int64 */
            revision: number;
            /** Format: int32 */
            turn_cost: number;
        };
        /** @enum {string} */
        GoWindowStatusView: "ok" | "rate_limited";
        GoWindowView: {
            observed_at: string;
            resets_at?: string | null;
            status?: components["schemas"]["GoWindowStatusView"] | null;
            /** Format: int32 */
            used_permille: number;
        };
        GoalBody: {
            /** @description `set`, `clear`, `pause` или `resume`. */
            action: string;
            /** @description Обязательно только для `set`. */
            objective?: string | null;
            /** Format: int64 */
            token_budget?: number | null;
        };
        GoalOutcome: {
            requested: {
                /** Format: uuid */
                command_id: string;
            };
        } | {
            already_requested: {
                /** Format: uuid */
                command_id: string;
            };
        };
        GoalView: {
            objective: string;
            /**
             * Format: uuid
             * @description Откат, отгородивший исполнение, записавшее цель; `null` — цель текущая.
             */
            rewound_by?: string | null;
            status: string;
            /** Format: int64 */
            time_used_seconds: number;
            /** Format: int64 */
            token_budget?: number | null;
            /** Format: int64 */
            tokens_used: number;
            /** Format: int64 */
            turns_used?: number | null;
            /** Format: date-time */
            updated_at: string;
        };
        Group: {
            created_at: string;
            icon?: components["schemas"]["GroupIcon"] | null;
            /** Format: uuid */
            id: string;
            name: string;
            /** Format: int32 */
            position: number;
        };
        GroupBody: {
            icon?: components["schemas"]["GroupIcon"] | null;
            name: string;
        };
        GroupCount: {
            /** Format: int64 */
            count: number;
            /** Format: uuid */
            id: string;
        };
        /**
         * @description Значок группы из постоянного набора; тот же список проверяет база.
         * @enum {string}
         */
        GroupIcon: "folder" | "briefcase" | "home" | "star" | "code" | "rocket" | "book" | "flask" | "wrench" | "server" | "globe" | "heart" | "user" | "users" | "gamepad" | "music";
        GroupPatch: {
            icon?: components["schemas"]["GroupIcon"] | null;
            name?: string | null;
            /** Format: int32 */
            position?: number | null;
        };
        /** @description Закрепление сессии внутри одной группы; глобальное `pinned` живёт отдельно. */
        GroupPinView: {
            /** Format: uuid */
            group_id: string;
            pinned_at: string;
        };
        GroupsBody: {
            group_ids: string[];
        };
        /** @description Вердикт стража: измерения, нарушившие пороги, и строка для `detail`. */
        GuardVerdict: {
            /** @description Хотя бы один порог нарушен (старение отменяет блокировку). */
            blocked: boolean;
            /** @description Одна английская строка для ответа и элемента очереди. */
            detail?: string | null;
            /** @description Метрики старше `metrics_max_age`: страж не включается. */
            stale: boolean;
            /** @description Человеческие имена нарушенных порогов (пусто — машина свободна). */
            violations: string[];
        };
        HarnessRef: {
            /** @description Поддерживает ли харнесс цели; старые записи без колонки дают `false`. */
            goals?: boolean;
            id: string;
            provider: string;
            title: string;
        };
        HarnessView: {
            /** @description Учётная запись лимитов харнесса (`account` в worker.toml); `owner` по умолчанию. */
            account: string;
            /** @description Вход провайдера по пометке воркера: `ok` или `required`. */
            auth: string;
            /**
             * @description Почему вход потерян: `sso_required`, если вход идёт через SSO и код устройства не
             *     поможет; `null` — обычная потеря входа или вход в порядке.
             */
            auth_reason?: string | null;
            /** @description Команды и навыки, которые CLI может выполнить; пусто без `slash_catalog_v1`. */
            catalog: components["schemas"]["CatalogView"][];
            /** @description Поддерживает ли харнесс цели. */
            goals: boolean;
            id: string;
            images: boolean;
            /** @description Установленная версия CLI; `null`, если воркер старше `cli_versions_v1`. */
            installed_version?: string | null;
            /** @description Последний выпуск из реестра npm; `null`, если он неизвестен. */
            latest_version?: string | null;
            /** @description Минимальная поддерживаемая версия из кода адаптера. */
            min_version?: string | null;
            models: components["schemas"]["ModelView"][];
            permission_modes: string[];
            provider: string;
            /**
             * @description Почему песочница харнесса не работает на машине (сейчас только Codex): код вроде
             *     `bwrap_namespace_denied`; `null`, если работает или воркер старый.
             */
            sandbox_unavailable?: string | null;
            settings_midsession: boolean;
            settings_midsession_effort: boolean;
            title: string;
            /** @description Команда обновления для способа установки; хаб её не выполняет. */
            update_command?: string | null;
        };
        HibernateSettings: {
            /**
             * Format: int32
             * @description `None` — «Выключено».
             */
            idle_minutes?: number | null;
        };
        History: {
            series: components["schemas"]["ProviderSeries"][];
            /** @description Медианы скорости ответа по моделям; Codex не передаёт времени генерации и сюда не попадает. */
            speed: components["schemas"]["ModelSpeedSummary"][];
            usage: components["schemas"]["UsageDay"][];
        };
        HistoryPage: {
            items: components["schemas"]["TimelineItem"][];
            next_after?: string | null;
            next_before?: string | null;
            /** @description Расход и цена ходов, чьи блоки лежат на странице: строка под ответом не просит их отдельно. */
            runs: components["schemas"]["RunCostView"][];
        };
        /**
         * @description Найденный ответ или сообщение. `seq` — место в ленте (`created_seq` блока, `feed_seq`
         *     ввода); `jump_seq` — место верхнего предка вложенного блока субагента, иначе `seq`.
         */
        Hit: {
            /** @description Сессия в архиве (или принятый делегат до уборки). */
            archived: boolean;
            /** Format: uuid */
            block_id: string | null;
            /** Format: uuid */
            conversation_id: string;
            conversation_title: string;
            created_at: string;
            harness: string;
            /** Format: uuid */
            input_id: string | null;
            /** Format: int64 */
            jump_seq: number;
            kind: components["schemas"]["HitKind"];
            model: string;
            origin_kind: components["schemas"]["OriginKind"] | null;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; агенту такие совпадения не отдаются; пусто у видимой.
             */
            rewound_by?: string | null;
            /** Format: int64 */
            seq: number;
            snippet: components["schemas"]["SnippetSegment"][];
        };
        /** @enum {string} */
        HitKind: "answer" | "message";
        HoldView: {
            /** @enum {string} */
            reason: "run_in_progress";
        } | {
            /** @enum {string} */
            reason: "awaiting_user_request";
        } | {
            /** @enum {string} */
            reason: "context_maintenance";
        } | {
            /** @enum {string} */
            reason: "no_live_execution";
        } | {
            /** @enum {string} */
            reason: "execution_starting";
        } | {
            /** @enum {string} */
            reason: "storage_low";
        } | {
            /** Format: uuid */
            conflict_conversation_id: string;
            /** @enum {string} */
            reason: "workdir_busy";
        } | {
            /** Format: uuid */
            input_id: string;
            machine_reason?: string | null;
            /** @enum {string} */
            reason: "attachments_pending";
        } | {
            /** @description Учётная запись провайдера; для `owner` ключа в JSON нет. */
            account?: string;
            provider: string;
            /** @enum {string} */
            reason: "quota_exhausted";
            /** Format: date-time */
            wake_at: string;
            window: string;
        } | {
            /** @description Учётная запись провайдера; для `owner` ключа в JSON нет. */
            account?: string;
            provider: string;
            /** @enum {string} */
            reason: "weekly_reserve";
            /** Format: date-time */
            resets_at?: string | null;
        } | {
            /** @enum {string} */
            reason: "side_parent_busy";
        } | {
            /** @enum {string} */
            reason: "rewind_retiring";
        } | {
            /** Format: uuid */
            input_id: string;
            /** @enum {string} */
            reason: "rewind_preface_too_large";
        } | {
            /** Format: uuid */
            input_id: string;
            /** @enum {string} */
            reason: "codex_sandbox_unavailable";
        } | {
            /** @enum {string} */
            reason: "machine_not_reconciled";
        } | {
            /** Format: uuid */
            input_id: string;
            /** @enum {string} */
            reason: "capability_missing";
        };
        HotspotView: {
            /** Format: int64 */
            bytes: number;
            /**
             * Format: uuid
             * @description Рабочая копия беседы; пусто — каталог владельца.
             */
            conversation_id?: string | null;
            /** Format: int64 */
            incremental_bytes: number;
            /** @description `target`, `node_modules`, `svelte_kit` или `web_build`. */
            kind: string;
            measured_at?: string | null;
            /** @description Последняя запись сборки. */
            newest_at?: string | null;
            path: string;
            title?: string | null;
        };
        /** @description Коммит из итога сессии: короткий хеш и первая строка сообщения. */
        HubCommit: {
            sha: string;
            title: string;
        };
        /**
         * @description Факты события хаба. Текст для модели остаётся прежним, а здесь лежит то, что
         *     владелец видит в ленте.
         */
        HubEvent: {
            /**
             * Format: uuid
             * @description `alarm`: сработавший будильник.
             */
            alarm_id?: string | null;
            alarm_key?: string | null;
            /** @description `alarm` с условием `file`: путь и наблюдённый размер файла. */
            alarm_path?: string | null;
            /** Format: int64 */
            alarm_size?: number | null;
            /** @description Пачка сработавших будильников: по объекту на каждый. */
            alarms?: components["schemas"]["AlarmEvent"][] | null;
            answer?: string | null;
            /** Format: uuid */
            answer_block_id?: string | null;
            /** Format: int64 */
            answer_bytes?: number | null;
            /**
             * Format: date-time
             * @description `alarm`: когда будильник взвели.
             */
            armed_at?: string | null;
            /** @description Ответ кончается вопросом в тексте, а не карточкой. */
            asks_in_text?: boolean | null;
            branch?: string | null;
            branch_kept?: boolean | null;
            /** Format: int64 */
            changed_files?: number | null;
            /** Format: uuid */
            child_id?: string | null;
            /** @description `accepted`: событие ушло другому подписчику, а не принявшему родителю. */
            closed?: boolean | null;
            commits?: components["schemas"]["HubCommit"][] | null;
            /** @description `alarm`: разобранное условие в именах полей `alarm_set`. */
            condition?: unknown;
            cpu_busy?: boolean | null;
            /** @description `approval`: `allowed`, `denied`, `failed` или `lapsed`. */
            decision?: string | null;
            detail?: string | null;
            /** @description `machine_*` и `lease_long_hold`: числа и имена, из которых собран английский текст. */
            details?: unknown;
            /** Format: int64 */
            duration_ms?: number | null;
            fired_reason?: string | null;
            /**
             * @description `session_result`, `asked`, `stalled`, `failed`, `quota_paused`, `stopped`,
             *     `accepted`, `approval` или `deleted`.
             */
            kind: string;
            /** Format: date-time */
            last_event_at?: string | null;
            /**
             * Format: uuid
             * @description `machine_*`: машина, о которой говорит предупреждение.
             */
            machine_id?: string | null;
            /** @description `machine_*`: имя машины для заголовка в ленте. */
            machine_name?: string | null;
            /** @description `alarm`: заметка себе, доставленная вместе с событием. */
            note?: string | null;
            /** @description `true`: толчки кончились без маркера, итог отпущен правилом. */
            nudge_exhausted?: boolean | null;
            /**
             * Format: int64
             * @description Сколько автоматических толчков получила цель до этого итога.
             */
            nudges?: number | null;
            outcome?: string | null;
            phase?: string | null;
            /** @description `plan_reminder`: номера задач плана, названных в сводке. */
            plan_tasks?: number[] | null;
            process_alive?: boolean | null;
            provider?: string | null;
            question?: string | null;
            /**
             * Format: uuid
             * @description `turn_hung`: ввод в очереди, который можно влить по кнопке «Влить».
             */
            queued_input_id?: string | null;
            reason?: string | null;
            /** Format: uuid */
            request_id?: string | null;
            /**
             * Format: date-time
             * @description `limit_resumed` и `quota_paused`: когда лимит сбросится или сбросился.
             */
            resets_at?: string | null;
            /** Format: uuid */
            session_id?: string | null;
            /** @description `alarm` с условием `session_state`: цели и их состояние на момент срабатывания. */
            sessions?: components["schemas"]["AlarmSession"][] | null;
            state?: string | null;
            /** @description Итоги тестовых прогонов последнего хода: nextest, Playwright, vitest. */
            tests?: components["schemas"]["TestSummary"][] | null;
            /**
             * Format: int64
             * @description `todo_reminder`: ревизия списка задач, о которой напомнили.
             */
            todo_revision?: number | null;
            /** Format: int64 */
            tokens_in?: number | null;
            /** Format: int64 */
            tokens_out?: number | null;
            /** @description `turn_hung`: как именно спасён ход — `steered`, `interrupted`, `nudged`. */
            turn_hung_action?: string | null;
            /**
             * Format: uuid
             * @description `turn_hung`: эпизод зависания, к которому привязаны кнопки карточки.
             */
            turn_hung_episode?: string | null;
            /** @description `turn_hung`: это карточка владельцу с действиями, а не тихая строка ленты. */
            turn_hung_notice?: boolean | null;
            /** Format: int64 */
            turns?: number | null;
            /** Format: date-time */
            until?: string | null;
            window?: string | null;
            /**
             * Format: int64
             * @description Сумма ходов без ожидания владельца: разрешения и вопросы внутри хода.
             */
            working_ms?: number | null;
            /** @description `accepted`: `removed`, `none`, `dirty` или `failed`. */
            worktree?: string | null;
        };
        ImageItem: {
            /**
             * Format: uuid
             * @description Ссылка на `/api/v1/attachments/{id}/content` у вложения и файла.
             */
            attachment_id?: string | null;
            /** Format: uuid */
            block_id?: string | null;
            created_at: string;
            /** Format: int32 */
            height?: number | null;
            /** @description `<kind>:<uuid>`; тот же адрес принимает `around`. */
            id: string;
            /** Format: uuid */
            input_id?: string | null;
            kind: components["schemas"]["ImageKind"];
            /**
             * Format: uuid
             * @description Ссылка на `/api/v1/media/{id}` у картинки блока.
             */
            media_id?: string | null;
            mime: string;
            name?: string | null;
            /** @description Место в ленте: переход к сообщению или блоку. */
            seq: string;
            /** Format: int64 */
            size: number;
            /** Format: int32 */
            width?: number | null;
        };
        /**
         * @description Что за картинка: от этого зависит адрес выдачи файла.
         * @enum {string}
         */
        ImageKind: "input_attachment" | "block_media" | "block_file";
        ImagesPage: {
            /** @description Старые первыми. */
            items: components["schemas"]["ImageItem"][];
            next_after?: string | null;
            next_before?: string | null;
            /**
             * Format: int64
             * @description Сколько картинок старше `items[0]`: по нему считается номер в просмотрщике.
             */
            offset: number;
            /** Format: int64 */
            total: number;
        };
        /** @description Живая привязка к пустому полю ввода: только на текущий успешный ход. */
        InlineSuggestionInsert: {
            /** @description Непрозрачный отпечаток происхождения, контрольной суммы, пустого поля и настроек. */
            binding: string;
            /**
             * Format: int64
             * @description Ревизия пустого поля из забора №270.
             */
            empty_revision: number;
            source: components["schemas"]["InlineSuggestionSource"];
        };
        /** @description Успех подстановки — обычная ревизия черновика и та же привязка, без текста. */
        InlineSuggestionInserted: {
            binding: string;
            /** Format: int64 */
            draft_revision: number;
            draft_updated_at?: string | null;
            source: components["schemas"]["InlineSuggestionSource"];
        };
        /** @description Происхождение проверенного предложения: только идентификаторы и ревизии, без текста. */
        InlineSuggestionSource: {
            /** Format: uuid */
            block_id: string;
            /** Format: int64 */
            block_revision: number;
            /**
             * Format: int64
             * @description Подтверждённая воркером ревизия согласия, с которой ответ получил инструкцию.
             */
            consent_revision: number;
            /** Format: int64 */
            execution_generation: number;
            /** Format: uuid */
            execution_id: string;
            /** Format: uuid */
            input_command_id: string;
            /** Format: uuid */
            input_id: string;
        };
        /** @description Проверенная терминальная фраза и её байтовые границы в тексте блока. */
        InlineSuggestionText: {
            /**
             * Format: int64
             * @description Смещение конца фразы (не включая закрывающую скобку), в байтах UTF-8.
             */
            end: number;
            source: components["schemas"]["InlineSuggestionSource"];
            /**
             * Format: int64
             * @description Смещение начала фразы в тексте блока, в байтах UTF-8.
             */
            start: number;
            text: string;
        };
        /**
         * @description Ответ проекции: `suggestion` есть и у выключенного согласия (история), `insert` — только
         *     для текущего хода, когда поле пусто и все привязки совпали.
         */
        InlineSuggestionView: {
            /** Format: uuid */
            block_id: string;
            insert?: components["schemas"]["InlineSuggestionInsert"] | null;
            /** Format: int64 */
            revision: number;
            suggestion?: components["schemas"]["InlineSuggestionText"] | null;
        };
        InputContentBlock: {
            text: string;
            /** @enum {string} */
            type: "text";
        } | (components["schemas"]["AttachmentView"] & {
            /** @enum {string} */
            type: "attachment";
        });
        /**
         * @description Форма `inputs.origin` для клиентов. После удаления отправителя остаются только
         *     `kind`, `chain_depth` и `sender_deleted`.
         */
        InputOrigin: {
            /** Format: int32 */
            chain_depth: number;
            event?: components["schemas"]["HubEvent"] | null;
            /** Format: uuid */
            from?: string | null;
            harness?: string | null;
            kind: string;
            model?: string | null;
            sender_deleted?: boolean | null;
            sha256?: string | null;
            title?: string | null;
        };
        /** @enum {string} */
        InputState: "queued" | "dispatched" | "on_machine" | "transmitting" | "accepted" | "acceptance_unconfirmed" | "cancelled" | "rejected";
        InputView: {
            attachments: components["schemas"]["AttachmentView"][];
            content: components["schemas"]["InputContentBlock"][];
            created_at: string;
            created_seq: string;
            feed_seq?: string | null;
            /** Format: uuid */
            id: string;
            idempotency_key: string;
            origin?: components["schemas"]["InputOrigin"] | null;
            /** Format: uuid */
            retry_of?: string | null;
            /**
             * Format: int64
             * @description Ревизия текста и вложений: правка ожидающего ввода идёт сравнением-и-заменой.
             */
            revision: number;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
            state: string;
        };
        /** @description Закрытая форма подстановки: ни текста, ни модели, ни пути, ни команды. */
        InsertSuggestion: {
            binding: string;
            /** Format: uuid */
            block_id: string;
            /** Format: int64 */
            block_revision: number;
            /** Format: int64 */
            consent_revision: number;
            device_id?: string | null;
            /** Format: int64 */
            empty_revision: number;
            /** Format: int64 */
            execution_generation: number;
            /** Format: uuid */
            execution_id: string;
            /** Format: uuid */
            input_command_id: string;
            /** Format: uuid */
            input_id: string;
        };
        /** @description Задача и последний хвост её вывода. */
        JobDetail: {
            job: components["schemas"]["JobView"];
            /** @description Хвост на хабе: живой, пока идёт, и итоговый после конца (не больше 64 КиБ). */
            output_tail: string;
        };
        JobList: {
            items: components["schemas"]["JobView"][];
        };
        /** @enum {string} */
        JobState: "pending" | "fired" | "cancelled" | "failed";
        /** @description Задача для клиентов: без вывода (его отдают отдельные чтения). */
        JobView: {
            cancel_requested: boolean;
            /** Format: uuid */
            conversation_id?: string | null;
            conversation_title?: string | null;
            /** Format: date-time */
            created_at: string;
            /** Format: int64 */
            duration_ms?: number | null;
            end_reason?: string | null;
            /** Format: int32 */
            exit_code?: number | null;
            /** Format: int32 */
            expected_minutes: number;
            /** Format: date-time */
            finished_at?: string | null;
            has_log: boolean;
            /** Format: uuid */
            id: string;
            labels: string[];
            late_report?: Record<string, never> | null;
            lease: string;
            /**
             * Format: uuid
             * @description Пусто, пока задача ждёт раннер (`waiting_runner`).
             */
            machine_id?: string | null;
            machine_name?: string | null;
            /**
             * @description Машина не на связи, а задача не закончена; в событии всегда `false`: связь машины
             *     приходит событиями машин.
             */
            machine_offline: boolean;
            /** Format: int64 */
            output_bytes: number;
            /** @description Каталог на несущей, куда собраны результаты. */
            outputs_dir?: string | null;
            outputs_note?: string | null;
            /** @description Причина окончательной недоставки итога сообщением. */
            result_error?: string | null;
            shell: string;
            source?: components["schemas"]["SourceView"] | null;
            /** Format: date-time */
            started_at?: string | null;
            state: string;
            /** Format: int32 */
            timeout_minutes: number;
            title?: string | null;
            truncated: boolean;
            workdir?: string | null;
        };
        JoinCodeBody: {
            /** @description Имя новой машины, до 64 знаков. */
            name: string;
        };
        /** @description Код показывается один раз; `command` кода не содержит. */
        JoinCodeView: {
            /** @description 26 знаков Crockford base32 группами по 4 через дефис. */
            code: string;
            /** @description `curl … | bash -s -- join --hub <адрес> --pin sha256:<hex>`. */
            command: string;
            /** Format: date-time */
            expires_at: string;
            /** Format: uuid */
            machine_id: string;
        };
        /** @description Страница ленты одного субагента: корень (вызов) и его потомки по любой глубине. */
        LanePage: {
            /** @description Потомки корня по возрастанию `created_seq`; сам корень сюда не входит. */
            items: components["schemas"]["BlockView"][];
            next_before?: string | null;
            root: components["schemas"]["BlockView"];
        };
        /** @description Последний выпуск, о котором стоит сказать владельцу. */
        LatestRelease: {
            /** @description Заметки выпуска без хвоста «Файлы», Markdown, не больше 32 КиБ. */
            notes_markdown: string;
            /** @description Публикация выпуска, RFC 3339. */
            published_at: string;
            /** @description Версия без `v`, как в заголовке `compose.yaml`. */
            version: string;
        };
        LeakedView: {
            /** Format: int64 */
            age_s: number;
            comm: string;
            /** Format: uuid */
            conversation_id?: string | null;
            /** Format: uuid */
            execution_id: string;
            /** Format: int32 */
            pid: number;
            /** Format: int64 */
            rss_bytes: number;
            title?: string | null;
        };
        /** @description Запись очереди. Времена — в часах хаба. */
        LeaseEntryView: {
            /**
             * Format: uuid
             * @description Сессия исполнения, если хаб знает его на этой машине.
             */
            conversation_id?: string | null;
            /** @description Имя рабочего каталога клиента. */
            dir: string;
            /** Format: uuid */
            execution_id?: string | null;
            holder: components["schemas"]["LeaseHolder"];
            kind: components["schemas"]["LeaseKind"];
            label: string;
            lease_id: string;
            /**
             * Format: int32
             * @description Место в очереди с единицы; `null` у держателей.
             */
            position?: number | null;
            requested_at?: string | null;
            /** @description Время выдачи; `null` у ожидающих. */
            since?: string | null;
            /** Format: int32 */
            weight: number;
        };
        /** @enum {string} */
        LeaseHolder: "execution" | "owner";
        /** @enum {string} */
        LeaseKind: "gate" | "build";
        /** @description Последнее полное состояние очереди машины. */
        LeaseStateView: {
            holders: components["schemas"]["LeaseEntryView"][];
            /** @description Время снимка на машине, в часах хаба. */
            observed_at: string;
            /** Format: int32 */
            slots: number;
            waiters: components["schemas"]["LeaseEntryView"][];
        };
        /** @description Ожидание исполнения в очереди: свидетельство активности `lease_wait`. */
        LeaseWait: {
            kind: components["schemas"]["LeaseKind"];
            /** Format: int32 */
            position: number;
            since: string;
        };
        /** @enum {string} */
        LimitBindingAvailabilityView: "available" | "orphaned_key" | "orphaned_target" | "invalid_native_target";
        /** @enum {string} */
        LimitConflictCode: "foreign_owner" | "unknown_target_machine" | "conflicting_local_labels" | "local_source_label_mismatch" | "manual_target_unavailable" | "invalid_native_override" | "invalid_stored_rule";
        LimitConflictView: {
            accounts?: string[];
            code: components["schemas"]["LimitConflictCode"];
            target?: components["schemas"]["LimitSourceTargetView"] | null;
            text: string;
        };
        /** @description Пометка, которая появляется за `days` дней до события. */
        LimitDaysNote: {
            /** Format: int32 */
            days: number;
            enabled: boolean;
        };
        LimitDisplay: {
            hidden: string[];
            /**
             * @description Названия подписок от владельца по id реестра: показываются вместо названия тарифа и
             *     названия из реестра.
             */
            names: {
                [key: string]: string;
            };
            notes: components["schemas"]["LimitDisplayNotes"];
            /** @description Идентификаторы подписок из `GET /api/v1/subscriptions` в порядке показа. */
            order: string[];
            view: components["schemas"]["LimitDisplayMode"];
        };
        /** @enum {string} */
        LimitDisplayMode: "icons" | "line" | "cards" | "hidden";
        LimitDisplayNotes: {
            credits: components["schemas"]["LimitToggleNote"];
            login: components["schemas"]["LimitDaysNote"];
            payment: components["schemas"]["LimitDaysNote"];
        };
        /** @description Тело `PUT /api/v1/limit-display`: настройки показа целиком; названия можно не присылать. */
        LimitDisplayUpdate: {
            hidden: string[];
            /**
             * @description Названия подписок по id реестра. Без поля (прежняя PWA) сохранённые остаются; объект
             *     заменяет их целиком, `{}` убирает все. Одно название убирает отсутствие его ключа.
             */
            names?: {
                [key: string]: string;
            } | null;
            notes: components["schemas"]["LimitDisplayNotes"];
            /** @description Идентификаторы подписок из `GET /api/v1/subscriptions` в порядке показа. */
            order: string[];
            view: components["schemas"]["LimitDisplayMode"];
        };
        /** @enum {string} */
        LimitEvidenceView: "confirmed" | "pending_listed" | "pending_unlisted" | "legacy";
        /** @enum {string} */
        LimitImpactEffect: "holds_removed" | "hold_added" | "conflict" | "target_changed" | "authorization_reset" | "unchanged";
        /** @enum {string} */
        LimitLegacyCode: "unknown_harness" | "missing_model" | "legacy_model_id" | "unconfirmed_model";
        LimitLegacyModelView: {
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
            model: string;
            resolution: components["schemas"]["LimitResolutionView"];
        };
        LimitLegacyView: {
            code: components["schemas"]["LimitLegacyCode"];
            text: string;
        };
        LimitMachineView: {
            /** Format: uuid */
            id: string;
            name: string;
        };
        LimitOriginView: {
            /** @enum {string} */
            kind: "auto";
        } | {
            /** @enum {string} */
            kind: "manual";
            /** Format: int64 */
            revision: number;
        };
        LimitPhysicalView: {
            /** @description Проверенная метка учётной записи; негодная читается как `owner`. */
            account: string;
            /** @description Провайдер, от имени которого харнесс сообщает показания. */
            provider: string;
        };
        /** @enum {string} */
        LimitReadingView: "observed" | "missing";
        LimitResolutionView: {
            account: string;
            evidence: components["schemas"]["LimitEvidenceView"];
            /** @enum {string} */
            kind: "subscription";
            origin: components["schemas"]["LimitOriginView"];
            readings: components["schemas"]["LimitReadingView"];
            subscription: string;
            subscription_label: string;
            summary: string;
        } | {
            evidence: components["schemas"]["LimitEvidenceView"];
            /** @enum {string} */
            kind: "outside";
            origin: components["schemas"]["LimitOriginView"];
            summary: string;
        } | {
            evidence: components["schemas"]["LimitEvidenceView"];
            /** @enum {string} */
            kind: "conflict";
            reason: components["schemas"]["LimitConflictView"];
            summary: string;
        } | {
            /** @enum {string} */
            kind: "legacy";
            reason: components["schemas"]["LimitLegacyView"];
            summary: string;
        };
        LimitSettings: {
            /**
             * Format: int32
             * @description Красный цвет, когда остаток меньше этого процента.
             */
            danger_remaining_pct: number;
            /**
             * Format: int32
             * @description Сколько недельного остатка оставить себе; `0` — без резерва.
             */
            reserve_remaining_pct: number;
            /**
             * Format: int32
             * @description Жёлтый цвет, когда остаток меньше этого процента.
             */
            warn_remaining_pct: number;
        };
        LimitSettingsBody: {
            settings: components["schemas"]["LimitSettings"] | null;
        };
        LimitSettingsView: {
            default_settings: components["schemas"]["LimitSettings"];
            is_default: boolean;
            settings: components["schemas"]["LimitSettings"];
        };
        LimitSourceAction: {
            /** @enum {string} */
            kind: "auto";
        } | {
            account: string;
            /** @enum {string} */
            kind: "pair";
            subscription: string;
        } | {
            /** @enum {string} */
            kind: "outside";
        };
        LimitSourceConsumerView: {
            allows_outside: boolean;
            group: components["schemas"]["ProviderGroupView"];
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
            models: components["schemas"]["LimitSourceModelView"][];
            options: components["schemas"]["LimitSourceTargetView"][];
            physical: components["schemas"]["LimitPhysicalView"];
            /** Format: int64 */
            rule_revision?: number | null;
        };
        LimitSourceKeyView: {
            group: components["schemas"]["ProviderGroupView"];
            harness: string;
            /** Format: uuid */
            machine_id: string;
        };
        LimitSourceModelView: {
            model: string;
            resolution: components["schemas"]["LimitResolutionView"];
        };
        LimitSourcePairView: {
            account: string;
            machines: components["schemas"]["LimitMachineView"][];
            readings: components["schemas"]["LimitReadingView"];
            short_label: string;
            subscription: string;
            subscription_label: string;
            summary: string;
        };
        LimitSourceRuleBriefView: {
            /** Format: int64 */
            revision?: number | null;
            saved: boolean;
            target: components["schemas"]["LimitSourceTargetView"];
        };
        LimitSourceRuleView: {
            availability: components["schemas"]["LimitBindingAvailabilityView"];
            group: components["schemas"]["ProviderGroupView"];
            harness: string;
            /** Format: uuid */
            machine_id: string;
            machine_name?: string | null;
            orphaned: boolean;
            reset_allowed: boolean;
            /** Format: int64 */
            revision: number;
            summary: string;
            target: components["schemas"]["LimitSourceTargetView"];
        };
        LimitSourceTargetView: {
            account: string;
            /** @enum {string} */
            kind: "pair";
            short_label: string;
            subscription: string;
            subscription_label: string;
        } | {
            /** @enum {string} */
            kind: "outside";
        };
        LimitSourcesKeyStateView: {
            models: components["schemas"]["LimitSourceModelView"][];
            rule?: components["schemas"]["LimitSourceRuleBriefView"] | null;
            summary: string;
        };
        LimitSourcesPreviewBody: {
            action: components["schemas"]["LimitSourceAction"];
            key: components["schemas"]["LimitSourceKeyView"];
            /** Format: int64 */
            revision: number;
        };
        LimitSourcesPreviewView: {
            action: components["schemas"]["LimitSourceAction"];
            changed: boolean;
            current: components["schemas"]["LimitSourcesKeyStateView"];
            group: components["schemas"]["ProviderGroupView"];
            harness: string;
            impacts: components["schemas"]["LimitWaitingImpactView"][];
            /** Format: uuid */
            machine_id: string;
            machine_name?: string | null;
            notice: string;
            preview_id: string;
            proposed: components["schemas"]["LimitSourcesKeyStateView"];
            reason: string;
            /** Format: int64 */
            revision: number;
        };
        LimitSourcesPutBody: {
            action: components["schemas"]["LimitSourceAction"];
            key: components["schemas"]["LimitSourceKeyView"];
            preview_id: string;
            /** Format: int64 */
            revision: number;
        };
        LimitSourcesView: {
            consumers: components["schemas"]["LimitSourceConsumerView"][];
            legacy: components["schemas"]["LimitLegacyModelView"][];
            machines: components["schemas"]["LimitMachineView"][];
            notice: string;
            /** Format: int64 */
            revision: number;
            rules: components["schemas"]["LimitSourceRuleView"][];
            sources: components["schemas"]["LimitSourcePairView"][];
        };
        LimitThresholdsView: {
            /**
             * Format: int32
             * @description Красный, когда остаток меньше этого процента.
             */
            danger_remaining_pct: number;
            /**
             * Format: int32
             * @description Сколько недельного остатка владелец оставляет себе; `0` — без резерва.
             */
            reserve_remaining_pct: number;
            /** Format: int64 */
            stale_after_secs: number;
            /** @description Устарело: раньше первый порог окрашивал полосу. Оставлено для старых клиентов. */
            warn_pcts: number[];
            /**
             * Format: int32
             * @description Жёлтый, когда остаток меньше этого процента.
             */
            warn_remaining_pct: number;
            /**
             * Format: int32
             * @description Действующий резерв как расход, %: совместимо с прежним полем (`100 - reserve`).
             */
            weekly_reserve_pct: number;
        };
        LimitToggleNote: {
            enabled: boolean;
        };
        LimitWaitingImpactView: {
            /** Format: uuid */
            conversation_id: string;
            current: components["schemas"]["LimitWaitingStateView"];
            effect: components["schemas"]["LimitImpactEffect"];
            proposed: components["schemas"]["LimitWaitingStateView"];
            /** Format: int64 */
            queued_inputs: number;
            reason: string;
            reserve_revoked: boolean;
            title: string;
            /** Format: int64 */
            wakes_cancelled: number;
        };
        LimitWaitingStateView: {
            other_waiting: boolean;
            target: string;
            waiting: string[];
        };
        /** @enum {string} */
        LimitWindowKind: "five_hour" | "weekly" | "monthly" | "weekly_fable";
        LimitsView: {
            /** Format: int64 */
            max_attachment_bytes: number;
            /** Format: int64 */
            max_attachments_per_input: number;
            /** Format: int64 */
            max_input_meta_bytes: number;
            /** Format: int64 */
            max_input_text_bytes: number;
            /** Format: int64 */
            queue_limit: number;
            /** Format: int64 */
            upload_chunk_bytes: number;
        };
        ListItem: components["schemas"]["AttributeView"] & {
            activity: components["schemas"]["ActivityView"];
            crunch: components["schemas"]["CrunchView"];
            effort: string;
            /** @description Назначенная публичная подписка Go; пусто у прежнего пути. */
            go_account?: string | null;
            /** @description Воркер уже подтвердил старт назначенной подписки. */
            go_confirmed?: boolean;
            /**
             * @description Незавершённые задачи на месте этого разговора: шапка и строка списка показывают
             *     их короткой сводкой, не трогая активность харнесса.
             */
            jobs: components["schemas"]["SessionJobsView"];
            last_activity_at?: string | null;
            model: string;
            /**
             * @description Конкретная модель за псевдонимом `model` (`fable[1m]` → `claude-fable-5-2`): из ходов
             *     сессии, до первого хода на этой модели — последнее наблюдение на машине; `None` — неизвестно.
             */
            model_resolved?: string | null;
            permission_mode: string;
            /**
             * @description Начало последнего ответа агента без разметки, до 160 символов: финальный текст
             *     основного агента в последнем завершённом ходе; `None` — ответа ещё нет.
             */
            preview?: string | null;
            queue: components["schemas"]["QueueView"];
            /** @description Решение маршрута, выбравшее исполнителя; `None` — запуск без маршрута. */
            routing?: unknown;
            /** @description До этого времени сессия отложена владельцем; срока в прошлом значит «уже вернулась». */
            snoozed_until?: string | null;
            /** Format: int32 */
            unread_count: number;
            /**
             * Format: int64
             * @description Сумма ходов без ожидания владельца; у живой сессии — вместе с текущим ходом.
             */
            working_ms: number;
        };
        ListPage: {
            counts: components["schemas"]["Counts"];
            items: components["schemas"]["ListItem"][];
            next_cursor?: string | null;
        };
        ListSnapshot: {
            /**
             * @description Открытые карточки облачных окон из служебного разговора: приходят через requests,
             *     хотя сам разговор не чат и в списке сессий не показан.
             */
            cloud_cards: components["schemas"]["RequestView"][];
            counts: components["schemas"]["Counts"];
            groups: components["schemas"]["Group"][];
            items: components["schemas"]["ListItem"][];
            limits: components["schemas"]["ProviderView"][];
            /**
             * @description Задачи досок плана корневых оркестраторов вне архива и корзины; готовые и
             *     отменённые — за 7 дней, не больше 50 оркестраторов. Снимок заменяет набор целиком.
             */
            plan_tasks: components["schemas"]["PlanTask"][];
            presets: components["schemas"]["PresetSummary"][];
            truncated: boolean;
        };
        LiveExecutionView: {
            /** Format: date-time */
            created_at: string;
            /** Format: uuid */
            execution_id: string;
            /** Format: int64 */
            generation: number;
            native_conversation_id?: string | null;
            outcome?: string | null;
            state: string;
        };
        /** @description Кусок журнала для инструмента и HTTP. */
        LogSlice: {
            eof: boolean;
            /** Format: int64 */
            next_offset: number;
            /** @description `full log expired`: полный журнал убран по сроку хранения, остался хвост. */
            note?: string | null;
            /** Format: int64 */
            offset: number;
            /** @description `tail` — живой или итоговый хвост на хабе, `log` — полный журнал после конца. */
            source: string;
            text: string;
            /**
             * Format: int64
             * @description Размер журнала, когда он известен.
             */
            total_bytes?: number | null;
        };
        LoginResumeBody: {
            /** @description Продолжать ли сессии, упавшие на входе, после удачного входа. */
            resume: boolean;
        };
        /** @description Состояние попытки для карточки машины и листа входа. */
        LoginView: {
            /** @description Только у `complete`: подпись подключения, к которому привязана машина. */
            account_label?: string | null;
            /** @description Только у `pending`: срок попытки. */
            expires_at?: string | null;
            /** @description Причина отказа: закрытый набор. */
            reason?: string | null;
            /**
             * Format: int64
             * @description Сколько сессий этой машины и харнесса упало на входе и ждёт продолжения.
             */
            resumable_count: number;
            /** @description Переключатель «Продолжить упавшие сессии»; по умолчанию включён. */
            resume: boolean;
            /** @description `pending`, `complete`, `failed`, `expired` или `cancelled`; `null` — попыток не было. */
            state?: string | null;
            /** @description Живой воркер умеет вход из приложения. */
            supported: boolean;
            /** @description `machine_unavailable` или `capability_missing`; `null` — вход доступен. */
            unavailable_reason?: string | null;
            /** @description Только у `pending`: ссылка на страницу входа OpenCode. */
            url?: string | null;
            /** @description Только у `pending`: код со страницы, если он есть в ссылке. */
            user_code?: string | null;
        };
        /** @enum {string} */
        MachineAccess: "pending" | "active" | "revoked";
        MachineArchiveBody: {
            archived: boolean;
            /** Format: int64 */
            revision: number;
        };
        /** @description Вход провайдера на одной машине учётной записи. */
        MachineCredentialView: {
            /** @description `null` — дата неизвестна (API-ключ, старый CLI). */
            expires_at?: string | null;
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
        };
        /** @description Сбросы лимитов, о которых сообщила одна машина учётной записи. */
        MachineCreditsView: components["schemas"]["CreditsView"] & {
            /** Format: uuid */
            machine_id: string;
            machine_name: string;
        };
        MachineDiagnosticsView: {
            capabilities: components["schemas"]["DiagnosticsCapabilitiesView"];
            chronology: components["schemas"]["DiagnosticsChronologyView"];
            configuration: components["schemas"]["ConfigurationPreflightView"];
            connection: components["schemas"]["DiagnosticsConnectionView"];
            excerpts: components["schemas"]["DiagnosticsExcerptView"][];
            generated_at: string;
            heartbeat: components["schemas"]["DiagnosticsHeartbeatView"];
            journals: components["schemas"]["DiagnosticsJournalsView"];
            machine: components["schemas"]["DiagnosticsMachineView"];
            metrics: components["schemas"]["DiagnosticsMetricsView"];
            sync: components["schemas"]["DiagnosticsSyncView"];
            versions: components["schemas"]["DiagnosticsVersionsView"];
        };
        /**
         * @description Запас машины для предпросмотра: минимум свободного диска, нагрузка на ядро,
         *     свободная память и свежесть метрик.
         */
        MachineHeadroom: {
            /** Format: double */
            free_disk_gb?: number | null;
            /** Format: double */
            load_per_core?: number | null;
            /** Format: double */
            mem_available_gb?: number | null;
            /** Format: date-time */
            observed_at?: string | null;
            stale: boolean;
        };
        MachineManagement: {
            access: components["schemas"]["MachineAccess"];
            archived: boolean;
            /** Format: int64 */
            revision: number;
            /** @description Возможность отзыва из веба по типу машины. Занятость проверяется при подтверждении. */
            revoke_supported: boolean;
        };
        MachineMcpServersView: {
            clis: components["schemas"]["McpCliView"][];
            /** @description Действующие значения worker.toml, пока список не задан. */
            delegate_defaults: string[];
            /** @description `null` — владелец ещё не трогал переключатели, воркер берёт worker.toml. */
            delegate_mcp_servers?: string[] | null;
        };
        MachineRef: {
            /** Format: uuid */
            id: string;
            name: string;
        };
        MachineRevokeBody: {
            confirm_disconnect: boolean;
            /** Format: uuid */
            confirm_machine_id: string;
            /** Format: int64 */
            revision: number;
        };
        MachineView: {
            /** @description Принимает ли машина делегатов и команды сессий других машин; включает владелец. */
            accepts_remote_work: boolean;
            allowed_roots: string[];
            /**
             * @description Обычная машина: `available`, `degraded` или `unavailable` по связи её воркера. Раннер
             *     (`role = "runner"`): `online`, `offline` или `unknown` по правилу доступности раннера
             *     (воркер подключён; `offline` только при отключённом воркере, подключённой несущей,
             *     свежем наблюдении и не меньше чем трёх неудачах подряд).
             */
            availability: string;
            availability_since?: string | null;
            capabilities: string[];
            containment?: string | null;
            /** @description Конец входа провайдера на этой машине: по строке на провайдера с известной датой. */
            credentials: components["schemas"]["CredentialView"][];
            harnesses: components["schemas"]["HarnessView"][];
            /** Format: int64 */
            heartbeat_age_ms?: number | null;
            home_dir?: string | null;
            /** Format: uuid */
            id: string;
            /** @description Машина помечена несущей раннеров (`canterlot-hub machine set-carrier`). */
            is_carrier: boolean;
            /** @description Метки раннера (например `build-host`, `kernel-6.12`); у обычной машины пусто. */
            labels: string[];
            lease?: components["schemas"]["LeaseStateView"] | null;
            limits_ok: boolean;
            management: components["schemas"]["MachineManagement"];
            metrics?: components["schemas"]["MetricsView"] | null;
            /**
             * @description CLI, обещанные образом контейнера и не установленные (`cli_missing_v1`): ни сессий, ни
             *     маршрутов на них нет. Пусто у машины без контейнера и у старого воркера.
             */
            missing_harnesses: components["schemas"]["MissingHarnessView"][];
            name: string;
            /**
             * @description Раннер: когда несущая сделала последнее наблюдение его достижимости (возраст берётся
             *     от этого времени); `null` у обычной машины и пока наблюдений нет.
             */
            observed_at?: string | null;
            /**
             * @description Раннер: время хаба, с которого он `offline`; `null`, пока он в другом состоянии, и у
             *     обычной машины. По нему этап C отсчитывает десять минут недоступности.
             */
            offline_since?: string | null;
            os?: string | null;
            /**
             * Format: uuid
             * @description Несущая машина раннера; у обычной машины `null`.
             */
            parent_machine_id?: string | null;
            /**
             * Format: int32
             * @description Ранг размещения раннера: больше — предпочтительнее; у обычной машины 0.
             */
            rank: number;
            /** @description `worker` (обычная машина) или `runner` (раннер, которого ведёт несущая машина). */
            role: string;
            sessions: components["schemas"]["SessionView"][];
            warnings: components["schemas"]["MachineWarning"][];
            watch?: components["schemas"]["WatchView"] | null;
            worker_version?: string | null;
        };
        /** @enum {string} */
        MachineWarning: "disk_usage_high" | "metrics_stale" | "limits_mismatch" | "cj_journal_stopped" | "sj_journal_stopped" | "cj_journal_sealed" | "sj_journal_sealed" | "memory_low" | "processes_leaked" | "opencode_go_missing";
        MachinesSnapshot: {
            items: components["schemas"]["MachineView"][];
        };
        MachinesView: {
            /** Format: int64 */
            disk_critical_free_gb: number;
            /** Format: int64 */
            disk_warn_free_gb: number;
            /**
             * Format: int32
             * @description Устарело: прежний порог по доле занятого места; клиент читает свободные гигабайты.
             */
            disk_warn_pct: number;
            /** Format: int64 */
            metrics_stale_after_secs: number;
        };
        /** @description Машина в безопасной владельческой проекции обслуживания: только своё имя и роль. */
        MaintenanceMachineView: {
            /** Format: uuid */
            id: string;
            name: string;
            /** @description `carrier` или `runner`. */
            role: string;
        };
        /** @description Задача владельца в очереди на затронутой машине: без команды, путей и вывода. */
        MaintenanceQueuedJobView: {
            /** Format: uuid */
            conversation_id: string | null;
            /** Format: uuid */
            id: string;
        };
        /**
         * @description Владельческая проекция активного обслуживания: только свои машины и свои задачи.
         *     Здесь нет причин, операций, координаторов, путей, команд, отпечатков и свидетельств.
         */
        MaintenanceStatusView: {
            active: boolean;
            handoff_unknown: boolean;
            machines: components["schemas"]["MaintenanceMachineView"][];
            queued_jobs: components["schemas"]["MaintenanceQueuedJobView"][];
            scope_changed: boolean;
        };
        /** @enum {string} */
        ManualPiPauseScope: "conversation" | "reason";
        ManualPiPauseView: {
            /** @description Индекс с нуля в массиве pause_reasons этого снимка или события. */
            index: number;
            scope: components["schemas"]["ManualPiPauseScope"];
        };
        McpCliView: {
            digest: string;
            error: string;
            harness: string;
            installed: boolean;
            servers: components["schemas"]["McpServerView"][];
            source: string;
        };
        McpConfigBody: {
            command?: string[];
            digests?: components["schemas"]["McpDigestBody"][];
            env?: components["schemas"]["McpSecretPairBody"][];
            harnesses: string[];
            headers?: components["schemas"]["McpSecretPairBody"][];
            keep_command?: boolean;
            keep_url?: boolean;
            name?: string;
            transport: string;
            url?: string;
        };
        McpConfigOutcome: {
            code: string;
            harness: string;
        };
        McpConfigResponse: {
            results: components["schemas"]["McpConfigOutcome"][];
        };
        McpDelegationBody: {
            servers: string[];
        };
        McpDigestBody: {
            digest: string;
            harness: string;
        };
        McpEnabledBody: {
            enabled: boolean;
            harness: string;
        };
        McpSecretPairBody: {
            keep?: boolean;
            key: string;
            value?: string;
        };
        McpServerView: {
            command: string;
            enabled: boolean;
            env_keys: string[];
            header_keys: string[];
            host: string;
            name: string;
            needs_auth: boolean;
            scope: string;
            transport: string;
        };
        MeView: {
            login: string;
            /** Format: uuid */
            owner_id: string;
            /**
             * Format: uuid
             * @description Сеанс браузера, которым пришёл запрос.
             */
            session_id: string;
        };
        /** @description Картинка в моделях чтения блока. */
        MediaView: {
            /** Format: int32 */
            height?: number | null;
            /** Format: uuid */
            media_id: string;
            mime: string;
            /** Format: int64 */
            size: number;
            /** Format: int32 */
            width?: number | null;
        };
        /** @description Использование записи агентами: чтения и попадания в выдачу поиска. */
        MemoryEntryUsageView: {
            /** Format: int32 */
            hits: number;
            /** Format: date-time */
            last_hit_at?: string | null;
            /** Format: date-time */
            last_read_at?: string | null;
            /** Format: int32 */
            reads: number;
        };
        /** @description Запись памяти для экрана владельца. */
        MemoryEntryView: {
            body: string;
            /** Format: date-time */
            created_at: string;
            /** @description Кто создал запись: `{kind: owner | agent | import, ...}`. */
            created_by: unknown;
            /** @description `work` или `personal`. */
            domain: string;
            expired: boolean;
            /** Format: uuid */
            id: string;
            kind: string;
            /** @description `domain`: для всего домена; `project`: для одного проекта. */
            level: string;
            /** @description Канонический рабочий каталог проекта; `None` у записи домена. */
            project?: string | null;
            project_label?: string | null;
            /** @description `active` или `archived`. */
            status: string;
            subject: string;
            /** Format: date-time */
            updated_at: string;
            /** @description Кто менял запись последним, в той же форме. */
            updated_by: unknown;
            /** @description Чтения агентом и попадания в выдачу поиска; нули и `null`, пока записи не касались. */
            usage: components["schemas"]["MemoryEntryUsageView"];
            /** Format: date-time */
            valid_until?: string | null;
            /** Format: int32 */
            version: number;
        };
        /** @description Страница списка: новые записи первыми. */
        MemoryListPage: {
            items: components["schemas"]["MemoryEntryView"][];
            /** @description Передайте в `cursor`, чтобы получить следующую страницу; `None` на последней. */
            next_cursor?: string | null;
        };
        /** @description Прошлое состояние записи. */
        MemoryRevisionView: {
            /** @description `update`, `archive` или `restore`: действие, которое сохранило это состояние. */
            action: string;
            /** @description Кто сохранил это состояние, в форме `created_by`. */
            actor: unknown;
            /** Format: date-time */
            at: string;
            body: string;
            /** Format: int64 */
            id: number;
            kind: string;
            project?: string | null;
            status: string;
            subject: string;
            /** Format: date-time */
            valid_until?: string | null;
            /** Format: int32 */
            version: number;
        };
        /** @description Недавний запрос, не давший ни одной записи. */
        MemoryUsageRecentEmpty: {
            /** Format: date-time */
            at: string;
            /** @description Последний компонент проекта; `None` у запроса всего домена. */
            project_label?: string | null;
            query: string;
        };
        /** @description Как агенты пользуются памятью домена. Считается только по вызовам инструментов. */
        MemoryUsageView: {
            /** Format: int64 */
            any_word_7d: number;
            /** Format: int64 */
            empty_7d: number;
            /** @description Новейшие 20 пустых запросов за 90 дней с сохранённым текстом. */
            recent_empty: components["schemas"]["MemoryUsageRecentEmpty"][];
            /** Format: int64 */
            searches_7d: number;
            /**
             * Format: date-time
             * @description Время самой старой оставшейся строки журнала; `None`, если журнал пуст.
             */
            since?: string | null;
            /**
             * Format: int64
             * @description Активные записи старше 30 дней без чтения агентом за последние 30 дней.
             */
            unread_30d: number;
        };
        MessageSnippet: {
            body: string;
            /** Format: date-time */
            created_at: string;
            /** Format: uuid */
            id: string;
            /** Format: int32 */
            position: number;
            /** @description Канонический workdir для `project`, пустая строка для `global`. */
            project_key: string;
            /** Format: int64 */
            revision: number;
            /** @description `global` или `project`. */
            scope: string;
            title: string;
            /** Format: date-time */
            updated_at: string;
        };
        MethodsView: {
            passkey: boolean;
            password: boolean;
        };
        MetricsView: {
            /** Format: int32 */
            cpu_cores: number;
            /** Format: int32 */
            cpu_permille: number;
            disks: components["schemas"]["DiskView"][];
            executions: components["schemas"]["ProcessView"][];
            /** Format: int32 */
            load15_centi: number;
            /** Format: int32 */
            load1_centi: number;
            /** Format: int32 */
            load5_centi: number;
            /** Format: int64 */
            machine_time_ms: number;
            /** Format: int64 */
            mem_available_bytes: number;
            /** Format: int64 */
            mem_total_bytes: number;
            /** Format: date-time */
            observed_at?: string | null;
            /** Format: date-time */
            received_at?: string | null;
        };
        /** @description CLI, обещанный образом контейнера и не установленный на машине. */
        MissingHarnessView: {
            /** @description Почему не установился в последний раз; `null`, если воркер причину не записал. */
            error?: string | null;
            id: string;
            title: string;
        };
        /** @description Строка ленты: конкретная модель сессии сменилась. */
        ModelChangeView: {
            created_at: string;
            created_seq: string;
            direction: components["schemas"]["ModelDirection"];
            /** Format: uuid */
            id: string;
            previous: string;
            resolved: string;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
        };
        /**
         * @description Куда сменилась конкретная модель.
         * @enum {string}
         */
        ModelDirection: "upgrade" | "downgrade" | "unknown";
        ModelSpeed: {
            /**
             * Format: int64
             * @description Медиана по запросам хода: от начала запроса до первого кадра ответа.
             */
            first_token_ms?: number | null;
            /**
             * Format: int64
             * @description Сумма времени генерации по запросам хода; нет, если его нельзя выделить честно.
             */
            generation_ms?: number | null;
            model: string;
            /** Format: int64 */
            output_tokens: number;
            /** Format: double */
            tokens_per_second?: number | null;
        };
        ModelSpeedSummary: {
            model: string;
            /** @description Весь запрошенный диапазон. */
            period: components["schemas"]["SpeedStats"];
            provider: string;
            /** @description Последний день диапазона в часовом поясе запроса. */
            today: components["schemas"]["SpeedStats"];
        };
        ModelUsageReport: {
            /**
             * @description У владельца есть недатированный расход из старых свёрток — независимо
             *     от выбранного диапазона; сам он входит только в итог без диапазона.
             */
            has_undated_usage: boolean;
            models: components["schemas"]["ModelUsageRow"][];
        };
        /**
         * @description Строка модели: счётчики — точные неотрицательные целые десятичными строками,
         *     чтобы не терять точность за пределами `Number.MAX_SAFE_INTEGER` у клиента.
         */
        ModelUsageRow: {
            cache_read_tokens: string;
            cache_write_tokens: string;
            input_tokens: string;
            model: string;
            output_tokens: string;
        };
        ModelUsageView: {
            /** Format: int64 */
            cache_read_tokens: number;
            /** Format: int64 */
            cache_write_tokens: number;
            /**
             * Format: int64
             * @description Сумма известных цен в микродолларах; у неполных ходов в неё входит известная часть.
             */
            cost_micro_usd?: number;
            /** Format: int64 */
            input_tokens: number;
            model: string;
            /** Format: int64 */
            output_tokens: number;
        };
        ModelView: {
            benchmarks?: components["schemas"]["BenchmarkView"] | null;
            /**
             * Format: int64
             * @description Окно контекста модели в токенах, если харнесс его знает.
             */
            context_window?: number | null;
            efforts: string[];
            /** @description Цены модели нулевые (сейчас только OpenCode); `null`: харнесс или воркер этого не знает. */
            free?: boolean | null;
            id: string;
            /** @description Модель принимает картинки; `null`: у харнесса это не свойство модели. */
            images?: boolean | null;
            resolved?: components["schemas"]["ResolutionView"] | null;
            title: string;
        };
        NativeAutoBody: {
            effort?: string | null;
            /** @description Указывают либо харнесс, либо тип задачи из политики владельца. */
            harness?: string | null;
            kind: components["schemas"]["NativeAutoKind"];
            level?: string | null;
            /** Format: uuid */
            machine_id: string;
            model: string;
            permission_mode: string;
            task_type?: string | null;
            workdir: string;
        };
        /** @enum {string} */
        NativeAutoKind: "native_auto";
        NativeAutoPreview: {
            candidate_index: number;
            effort: string;
            harness: string;
            label: string;
            model: string;
            reason: string;
        };
        NativeAutoReceipt: {
            candidate_index: number;
            /** Format: uuid */
            conversation_id: string;
            effort: string;
            harness: string;
            label: string;
            model: string;
            reason: string;
            started: boolean;
        };
        /** @description Ручной выбор из обзора владельца. Метка относится к подписке. */
        NativeStartBody: {
            effort: string;
            harness: string;
            label: string;
            /** Format: uuid */
            machine_id: string;
            model: string;
            permission_mode: string;
            revision: string;
            workdir: string;
        };
        NativeStartReceipt: {
            /** Format: uuid */
            conversation_id: string;
            /** @description Запись создания ещё не подтверждает запуск воркером. */
            started: boolean;
        };
        NewAttachment: {
            /** Format: uuid */
            conversation_id: string;
            mime?: string | null;
            name: string;
            sha256: string;
            /** Format: int64 */
            size: number;
        };
        NewSchedule: {
            /** Format: int32 */
            catch_up_minutes?: number | null;
            cron: string;
            go_intent?: components["schemas"]["ScheduleGoIntentValue"] | null;
            name: string;
            /** @description Ревизия показанного набора профилей при создании из редактора. */
            native_auto_revision?: string | null;
            overlap?: components["schemas"]["OverlapPolicy"] | null;
            precheck?: string | null;
            /** Format: int32 */
            precheck_timeout_seconds?: number | null;
            prompt: string;
            target: components["schemas"]["ScheduleTarget"];
            timezone?: string | null;
            title_template?: string | null;
        };
        NotificationsMuteBody: {
            /** @description `true` — не присылать пуши этой сессии и её делегатам. */
            muted: boolean;
        };
        /** @description Событие автопинка для `session_inspect` и PWA. */
        NudgeEventView: {
            at: string;
            /** Format: int32 */
            attempt: number;
            /** Format: uuid */
            id: string;
            outcome: string;
            signals: unknown;
        };
        NudgeEvents: {
            events: components["schemas"]["NudgeEventView"][];
        };
        /** @description Действующие значения правила: ответ `nudge_set` и снимок разговора. */
        NudgeRuleView: {
            /** Format: int32 */
            background_minutes: number;
            /** Format: int32 */
            consecutive: number;
            /** Format: int32 */
            context_warn_percent?: number | null;
            done_markers: string[];
            enabled: boolean;
            held: boolean;
            /** Format: int32 */
            idle_minutes: number;
            /** Format: int32 */
            max_consecutive: number;
            /** Format: int32 */
            max_total: number;
            /** Format: uuid */
            notify_session_id?: string | null;
            /** @description Файл отчёта: путь и рост считаются прогрессом. */
            report_file?: string | null;
            /** Format: uuid */
            session_id: string;
            set_by: string;
            /** Format: uuid */
            set_by_session?: string | null;
            state: string;
            /** Format: int32 */
            total: number;
        };
        NudgeState: {
            events: components["schemas"]["NudgeEventView"][];
            rule?: components["schemas"]["NudgeRuleView"] | null;
        };
        OpenCodeCatalogView: {
            /** @description Воркер на связи, умеет настройку и знает каталог OpenCode. */
            available: boolean;
            local?: components["schemas"]["OpenCodeSetting"] | null;
            /** @description Идентификаторы каталога при действующей настройке. */
            models: string[];
            providers: components["schemas"]["OpenCodeProvider"][];
            setting?: components["schemas"]["OpenCodeSetting"] | null;
            /**
             * @description `machine_unavailable`, `capability_missing`, `not_configured` или
             *     `catalog_unavailable`.
             */
            unavailable_reason?: string | null;
        };
        OpenCodePreviewBody: {
            setting?: components["schemas"]["OpenCodeSetting"] | null;
        };
        OpenCodePreviewView: {
            models: string[];
        };
        /** @description Провайдер машины, чьи модели отдаёт OpenCode. */
        OpenCodeProvider: {
            /**
             * Format: int32
             * @description Сколько из них бесплатных.
             */
            free: number;
            id: string;
            /** Format: int32 */
            models: number;
        };
        /** @description Значения тех же смыслов, что ключи `[opencode]`, плюс «только бесплатные». */
        OpenCodeSetting: {
            /** @description `provider/model`, идущая первой; `null` — порядок задаёт OpenCode. */
            default_model?: string | null;
            only_free?: boolean;
            /** @description Шаблоны идентификаторов по провайдеру; провайдер без записи отдаёт все модели. */
            provider_models?: {
                [key: string]: string[];
            };
            /** @description Провайдеры сверх `opencode-go`, который включён всегда. */
            providers: string[];
        };
        Opened: {
            /** Format: date-time */
            expires_at: string;
            over_budget: boolean;
            /** Format: uuid */
            request_id: string;
            /** Format: int64 */
            reservation_kopecks: number;
        };
        /**
         * @description Кто написал найденное сообщение: владелец, другая сессия, бриф запуска или итог делегата.
         * @enum {string}
         */
        OriginKind: "owner" | "message" | "spawn" | "result";
        /** @enum {string} */
        OverlapPolicy: "skip" | "allow";
        OwnerFileContent: {
            content: string;
            /** @description SHA-256 показанного содержимого или `absent`. */
            digest: string;
            files: components["schemas"]["OwnerMemoryFileView"][];
            harness: string;
            kind: string;
            mtime?: string | null;
            path: string;
            present: boolean;
            /** @description Почему файл не показан при `present = false`: пусто или `symlink`. */
            reason: string;
            /** Format: int64 */
            size: number;
            truncated: boolean;
        };
        OwnerFileView: {
            harness: string;
            kind: string;
            mtime?: string | null;
            path: string;
            present: boolean;
            /** @description Почему файл не показан при `present = false`: пусто или `symlink`. */
            reason: string;
            /** Format: int64 */
            size: number;
        };
        /** @description Одно сообщение владельца для списка перехода по своим сообщениям. */
        OwnerInputView: {
            /** Format: int64 */
            attachments_count: number;
            created_at: string;
            /** Format: uuid */
            id: string;
            origin?: components["schemas"]["InputOrigin"] | null;
            /** @description Первая часть текста без разбора: строку списка выбирает клиент. */
            preview: string;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
            /** @description Место ввода в ленте (`feed_seq`): по нему клиент прыгает к сообщению. */
            seq: string;
        };
        OwnerInputsPage: {
            items: components["schemas"]["OwnerInputView"][];
            next_before?: string | null;
        };
        OwnerMemoryFileView: {
            mtime?: string | null;
            name: string;
            /** Format: int64 */
            size: number;
        };
        OwnerMemoryProjectView: {
            /** Format: int64 */
            files: number;
            has_index: boolean;
            id: string;
        };
        OwnerOverviewView: {
            /** @description Живой воркер умеет записывать инструкции (instructions_write_v1). */
            can_write: boolean;
            files: components["schemas"]["OwnerFileView"][];
            memory_projects: components["schemas"]["OwnerMemoryProjectView"][];
        };
        OwnerSessionView: {
            /** @description Живые сеансы, вход которых подтвердил этот. */
            approved: string[];
            /**
             * Format: uuid
             * @description Сеанс, подтвердивший вход по QR.
             */
            approved_by?: string | null;
            /** Format: date-time */
            created_at: string;
            /** @description `null` — адрес неизвестен («IP неизвестен»). */
            created_ip?: string | null;
            current: boolean;
            /** Format: uuid */
            id: string;
            /** @description Подпись устройства по user agent и подсказкам клиента. */
            label?: string | null;
            last_ip?: string | null;
            /** Format: date-time */
            last_seen_at: string;
            location?: components["schemas"]["SessionLocationView"] | null;
            method: components["schemas"]["SignInMethod"];
            /** @description Имя от владельца. */
            name?: string | null;
            /** @description Сырой user agent для подробностей; заявлен клиентом. */
            user_agent?: string | null;
        };
        OwnerSessionsView: {
            /** Format: uuid */
            current_id: string;
            /**
             * Format: date-time
             * @description До какого момента текущий сеанс свеж (действия управления без повторного входа).
             */
            fresh_until?: string | null;
            /** Format: int32 */
            idle_timeout_days: number;
            /** @description Живые сеансы: текущий первым, затем по последней активности. */
            sessions: components["schemas"]["OwnerSessionView"][];
        };
        /**
         * @description Правка правила владельцем из PWA: агентских ограничений на потомков нет,
         *     владелец ставит правило на любую свою сессию.
         */
        OwnerUpdate: {
            /** Format: int32 */
            context_warn_percent?: number | null;
            done_markers?: string[] | null;
            enabled?: boolean | null;
            /** Format: int32 */
            idle_minutes?: number | null;
            /** Format: int32 */
            max_nudges?: number | null;
            paused?: boolean | null;
            text_preset?: string | null;
        };
        OwnerWriteBody: {
            base_digest: string;
            content: string;
            kind: string;
        };
        OwnerWriteView: {
            digest: string;
            kind: string;
            mtime?: string | null;
            path: string;
            present: boolean;
            /** Format: int64 */
            size: number;
        };
        PartView: {
            agent: string;
            /** Format: uuid */
            block_id: string;
            kind: string;
            model: string;
        };
        PasskeyChallengeView: {
            /**
             * Format: uuid
             * @description Обряд, к которому относится ответ ключа; живёт 5 минут, используется один раз.
             */
            challenge_id: string;
            /** @description `{publicKey: …}` для `navigator.credentials.create()` или `get()`. */
            options: Record<string, never>;
        };
        PasskeyReauthFinish: {
            /** Format: uuid */
            challenge_id: string;
            credential: Record<string, never>;
        };
        PasskeyRegisterFinish: {
            /** Format: uuid */
            challenge_id: string;
            credential: Record<string, never>;
            /** @description До 64 символов; без имени — подпись устройства, на котором ключ добавлен. */
            name?: string | null;
        };
        PasskeySignIn: {
            /** Format: uuid */
            challenge_id: string;
            /** @description `PublicKeyCredential.toJSON()`. */
            credential: Record<string, never>;
            /** @description Подсказки клиента для подписи устройства. */
            device?: unknown;
        };
        PasskeyStartBody: Record<string, never>;
        PasskeyView: {
            /** @description Ключ синхронизируется между устройствами (менеджер паролей, iCloud, Google). */
            backed_up: boolean;
            /** Format: date-time */
            created_at: string;
            /** Format: uuid */
            id: string;
            /** Format: date-time */
            last_used_at?: string | null;
            name: string;
        };
        PasskeysView: {
            passkeys: components["schemas"]["PasskeyView"][];
        };
        PasswordSignIn: {
            /** @description Подсказки клиента для подписи устройства: только для показа, не больше 2 КиБ. */
            device?: unknown;
            login: string;
            password: string;
        };
        PatchSchedule: {
            /** Format: int64 */
            base_revision: number;
            /** Format: int32 */
            catch_up_minutes?: number | null;
            cron?: string | null;
            go_intent?: components["schemas"]["ScheduleGoIntentValue"] | null;
            name?: string | null;
            /** @description При явном выборе native_auto в HTTP обязательна ревизия из предпросмотра. */
            native_auto_revision?: string | null;
            overlap?: components["schemas"]["OverlapPolicy"] | null;
            precheck?: string | null;
            /** Format: int32 */
            precheck_timeout_seconds?: number | null;
            prompt?: string | null;
            target?: components["schemas"]["ScheduleTarget"] | null;
            timezone?: string | null;
            title_template?: string | null;
        };
        PatchScheduled: {
            content?: components["schemas"]["ContentBlock"][] | null;
            /** Format: date-time */
            run_at?: string | null;
        };
        PauseReason: {
            /** @enum {string} */
            reason: "user_stop";
        } | {
            /** @enum {string} */
            reason: "fatal_error";
        } | {
            /** @enum {string} */
            reason: "process_exited";
        } | {
            /** @description Учётная запись провайдера; для `owner` ключа в JSON нет. */
            account?: string;
            /**
             * @description Не пусто: исчерпан бесплатный лимит провайдера моделей (OpenCode), а не окно подписки; здесь модель,
             *     которая в него упёрлась.
             */
            model?: string | null;
            provider?: string | null;
            /** @enum {string} */
            reason: "limit_reached";
            /** Format: date-time */
            resets_at?: string | null;
            /**
             * @description Своя пауза разговора на модели вне подписки харнесса: её ставит лимит самого
             *     провайдера сессии, а не подписка харнесса, поэтому сверка смены модели её не
             *     снимает, пока модель остаётся без подписки.
             */
            unmetered?: boolean;
            window?: string | null;
        } | {
            /** Format: uuid */
            input_id: string;
            /** @enum {string} */
            reason: "unconfirmed_delivery";
        } | {
            /** @enum {string} */
            reason: "owner_lost";
        } | {
            /** @enum {string} */
            reason: "restore_pending";
        } | {
            /** @enum {string} */
            reason: "hibernated";
        } | {
            compaction?: components["schemas"]["CompactionProgress"] | null;
            /** @enum {string} */
            reason: "session_stuck";
        } | {
            /** @enum {string} */
            reason: "repeated_failure";
        } | {
            compaction?: components["schemas"]["CompactionProgress"] | null;
            /** @enum {string} */
            reason: "context_exhausted";
        };
        PendingMachineView: {
            /**
             * Format: date-time
             * @description `null`: код уже обменян, воркер ещё не подключился.
             */
            code_expires_at?: string | null;
            /** Format: date-time */
            created_at: string;
            /** Format: uuid */
            machine_id: string;
            name: string;
        };
        PendingMachinesView: {
            items: components["schemas"]["PendingMachineView"][];
        };
        PlanCommit: {
            sha: string;
            subject: string;
        };
        PlanList: {
            /** @description Задачи по номерам с выведенными полями исполнителя. */
            tasks: components["schemas"]["PlanTaskDetail"][];
        };
        /**
         * @description Состояние задачи плана.
         * @enum {string}
         */
        PlanState: "waiting" | "in_progress" | "in_review" | "done" | "cancelled" | "blocked";
        /**
         * @description Задача плана: только хранимые поля. Так она идёт в снимок владельца и в
         *     `plan_task_changed`; исполнитель известен клиенту из списка разговоров.
         */
        PlanTask: {
            /** @description Задача убрана с доски, но сохранена для истории. */
            archived: boolean;
            /** Format: int32 */
            attempts: number;
            blocker: string | null;
            created_at: string;
            /** Format: uuid */
            executor_id: string | null;
            findings: string[];
            /** Format: uuid */
            id: string;
            note: string | null;
            /** Format: int32 */
            number: number;
            /** Format: uuid */
            orchestrator_id: string;
            /** Format: int64 */
            revision: number;
            state: components["schemas"]["PlanState"];
            title: string;
            updated_at: string;
        };
        /**
         * @description Задача с выведенными полями исполнителя: считается по запросу
         *     (`GET /api/v1/plan` и `plan_list`), в события не идёт.
         */
        PlanTaskDetail: components["schemas"]["PlanTask"] & {
            /** @description Коммиты ходов исполнителя, свежие первыми, без повторов, не больше 50. */
            commits: components["schemas"]["PlanCommit"][];
            /** @description Список коммитов неполон: обрезан или git не смог прочитать диапазон. */
            commits_truncated: boolean;
            /** Format: int64 */
            files_changed: number;
            /**
             * Format: uuid
             * @description Последний ответ основного агента исполнителя.
             */
            report_block_id: string | null;
            /**
             * Format: int64
             * @description Место этого ответа в ленте: ссылка открывает ленту сразу вокруг него.
             */
            report_seq: number | null;
        };
        Point: {
            observed_at: string;
            /** Format: double */
            used_pct: number;
            /** Format: int32 */
            used_permille: number;
        };
        /** @description Политика маршрутизации владельца. `None` в базе — встроенная политика. */
        Policy: {
            /** @default {} */
            max_parallel: {
                [key: string]: number;
            };
            /** @default {} */
            providers: {
                [key: string]: components["schemas"]["ProviderThresholds"];
            };
            /** @default {} */
            task_types: {
                [key: string]: components["schemas"]["TaskType"];
            };
            /** @default allow */
            unknown_limits: components["schemas"]["UnknownLimits"];
            /** @default [] */
            unlimited_models: string[];
        };
        /**
         * @description Подготовка машины: пакеты ставит cloud-init до прихода несущей, скрипт несущая выполняет
         *     от root после подъёма выхода в сеть и до запуска воркера. Владелец одобряет оба целиком.
         */
        Prepare: {
            packages?: string[];
            script?: string | null;
        };
        PresenceBody: {
            /** Format: uuid */
            conversation_id: string;
            /** @description `true` — чат открыт и виден; `false` — скрыт, закрыт или страница уходит. */
            visible: boolean;
        };
        /** @description Детальный ответ: текст только у пользовательских пресетов. */
        Preset: components["schemas"]["PresetSummary"] & {
            text?: string | null;
        };
        PresetBody: {
            description?: string | null;
            purpose?: components["schemas"]["PresetPurpose"];
            text: string;
            title: string;
        };
        /**
         * @description Вид пресета в списках и событиях.
         * @enum {string}
         */
        PresetKind: "clean" | "owner" | "custom" | "nudge";
        /** @description Кто создал пресет или внёс последнюю правку; текст правки не несёт. */
        PresetOrigin: {
            at?: string | null;
            /** @description `builtin`, `owner` или `agent`. */
            by: string;
            /** Format: uuid */
            conversation_id?: string | null;
            conversation_title?: string | null;
        };
        PresetPatchBody: {
            /** Format: int64 */
            base_revision: number;
            description?: string | null;
            text?: string | null;
            title?: string | null;
        };
        /**
         * @description Назначение пресета: обычные инструкции агента или текст автопинка.
         * @enum {string}
         */
        PresetPurpose: "instructions" | "nudge";
        /** @description Строка списка, события и снимка: текста пресета здесь нет. */
        PresetSummary: {
            created: components["schemas"]["PresetOrigin"];
            description: string;
            /** @description `clean`, `owner`, `nudge_default` или UUID пользовательского пресета. */
            id: string;
            kind: components["schemas"]["PresetKind"];
            last_edit?: components["schemas"]["PresetOrigin"] | null;
            /** @description `instructions` или `nudge`. */
            purpose: components["schemas"]["PresetPurpose"];
            /** Format: int64 */
            revision?: number | null;
            /** Format: int64 */
            text_bytes?: number | null;
            title: string;
            /** Format: int64 */
            used_by: number;
        };
        PreviewBody: {
            count?: number;
            cron: string;
            timezone?: string | null;
        };
        /** @description С чем сравнивать текущую конкретную модель сессии. */
        PreviousResolution: {
            /** @description Куда сменилась модель относительно него. */
            direction: components["schemas"]["ModelDirection"];
            /** @description Прежнее разрешение того же псевдонима. */
            previous: string;
        };
        /** @enum {string} */
        ProbeReason: "database" | "service";
        /** @enum {string} */
        ProbeStatus: "ok" | "not_ready";
        ProbeView: {
            reason?: components["schemas"]["ProbeReason"];
            services?: string[];
            status: components["schemas"]["ProbeStatus"];
        };
        ProcessView: {
            alive: boolean;
            /** Format: int32 */
            cpu_permille: number;
            /** Format: uuid */
            execution_id: string;
            /** Format: int64 */
            rss_bytes: number;
        };
        /**
         * @description Профиль в настройках бюджета: размеры машины и две ставки часа у провайдера на момент
         *     чтения. Цена часа работающей машины — их сумма.
         */
        ProfileView: {
            /**
             * Format: int64
             * @description Машина с публичным адресом: платится, пока машина есть в каталоге.
             */
            compute_kopecks_per_hour: number;
            /** Format: int32 */
            cores: number;
            /** Format: int32 */
            disk_gb: number;
            /**
             * Format: int64
             * @description Диск: платится, пока есть диск.
             */
            disk_kopecks_per_hour: number;
            /** Format: int32 */
            memory_gb: number;
        };
        ProjectEntryView: {
            can_create: boolean;
            digest: string;
            file_id: string;
            mtime?: string | null;
            path: string;
            present: boolean;
            reason: string;
            /** Format: int64 */
            size: number;
        };
        ProjectFileView: {
            content: string;
            digest: string;
            file_id: string;
            mtime?: string | null;
            path: string;
            present: boolean;
            reason: string;
            /** Format: int64 */
            size: number;
            truncated: boolean;
        };
        ProjectListView: {
            files: components["schemas"]["ProjectEntryView"][];
            /** @description Абсолютный корень репозитория или рабочий каталог без репозитория. */
            root: string;
        };
        ProjectWriteBody: {
            base_digest: string;
            content: string;
        };
        ProjectWriteView: {
            digest: string;
            file_id: string;
            mtime?: string | null;
            path: string;
            present: boolean;
            /** Format: int64 */
            size: number;
        };
        PromptSuggestionSettings: {
            /** @description Подсказки следующего сообщения в пустом поле ввода сессий Claude Code. */
            enabled: boolean;
        };
        PromptSuggestionView: {
            /** Format: date-time */
            created_at: string;
            /** Format: uuid */
            execution_id: string;
            /** @description Предсказанное следующее сообщение владельца, не длиннее 2 КиБ. */
            text: string;
        };
        ProposeBody: {
            /**
             * Format: int32
             * @description Сколько часов: 1..=4.
             */
            hours: number;
            /** @description Причина, которую увидит владелец на карточке. */
            reason: string;
        };
        ProviderBilling: {
            /**
             * Format: int64
             * @description Дней до оплаты: `0` — сегодня.
             */
            days_left?: number | null;
            /** @description Имя подписки: «Claude Max», «ChatGPT», «OpenCode Go», «Kimi». */
            label: string;
            /**
             * Format: date
             * @description Ближайшая дата оплаты в поясе `timezone`, начиная с сегодняшней.
             */
            next_payment_on?: string | null;
            /**
             * Format: int32
             * @description День месяца 1..31; `null` — не задан. 29–31 в коротком месяце — последний день.
             */
            pay_day?: number | null;
            /** @description `claude`, `codex`, `opencode` или `kimi`. */
            provider: string;
        };
        ProviderBillingBody: {
            /**
             * Format: int32
             * @description День месяца 1..31; `null` очищает. Поле обязательно, чтобы пустое тело не стирало день.
             */
            pay_day: number | null;
            /** @description `claude`, `codex` или `opencode`. */
            provider: string;
        };
        ProviderBillingView: {
            /** @description Все четыре провайдера в постоянном порядке. */
            providers: components["schemas"]["ProviderBilling"][];
            /** @description Пояс, в котором считаются дни (IANA). */
            timezone: string;
            /**
             * Format: date
             * @description Сегодняшняя дата в этом поясе.
             */
            today: string;
        };
        ProviderGroupView: {
            /** @enum {string} */
            kind: "native";
        } | {
            /** @enum {string} */
            kind: "prefix";
            prefix: string;
        };
        /** @description Незакрытый инцидент страницы статуса. */
        ProviderIncident: {
            name: string;
            /** @description Короткая ссылка на инцидент, если страница её дала. */
            url?: string | null;
        };
        ProviderSeries: {
            account: string;
            five_hour: components["schemas"]["Point"][];
            /** @description Месячная история; поля нет у старого ответа. */
            monthly?: components["schemas"]["Point"][] | null;
            provider: string;
            weekly: components["schemas"]["Point"][];
            weekly_fable: components["schemas"]["Point"][];
        };
        /**
         * @description Уровень, важный для маршрута; порядок — от лучшего к худшему.
         * @enum {string}
         */
        ProviderStatusLevel: "ok" | "degraded" | "maintenance" | "partial_outage" | "major_outage" | "unknown";
        /** @description Статус провайдера для клиентов. */
        ProviderStatusView: {
            /** @description Когда уровень сменился в последний раз. */
            changed_at: string;
            /** @description Важные для харнесса компоненты не в рабочем состоянии. */
            components: string[];
            console?: components["schemas"]["ConsoleStatus"] | null;
            /** @description Общая строка страницы, например «Partial System Outage». */
            description: string;
            /** @description Последнее удачное чтение страницы. */
            fetched_at?: string | null;
            /** @description До трёх незакрытых инцидентов. */
            incidents: components["schemas"]["ProviderIncident"][];
            /** @description Уровень по компонентам, важным для харнесса; `unknown` — данных нет или они устарели. */
            level: components["schemas"]["ProviderStatusLevel"];
            /** @description Последние известные данные старше трёх периодов опроса. */
            stale: boolean;
            /** @description Страница статуса для человека. */
            url: string;
        };
        /** @description Пороги провайдера в процентах расхода. */
        ProviderThresholds: {
            /**
             * Format: double
             * @default null
             */
            max_five_hour_percent: number | null;
            /**
             * Format: double
             * @default null
             */
            max_monthly_percent: number | null;
            /**
             * Format: double
             * @description Недельная квота Fable у Claude; без значения действует `max_weekly_percent`.
             * @default null
             */
            max_weekly_fable_percent: number | null;
            /**
             * Format: double
             * @default null
             */
            max_weekly_percent: number | null;
        };
        ProviderView: {
            /**
             * @description Учётная запись провайдера (`account` харнесса в worker.toml); `owner` по умолчанию.
             *     У провайдера на нескольких подписках строк по одной на каждую.
             */
            account: string;
            /**
             * @description Самый ранний конец входа провайдера на машинах этой учётной записи; `null` — дата
             *     неизвестна (API-ключ, старый CLI) или у провайдера такого входа нет. Сводное поле для
             *     клиентов, которые ещё не читают `machine_credentials`.
             */
            credential_expires_at?: string | null;
            credits?: components["schemas"]["CreditsView"] | null;
            /** @description `estimated`, когда CodexBar вывел расход из локальных журналов, иначе `exact`. */
            data_confidence: components["schemas"]["DataConfidence"];
            direct?: components["schemas"]["DirectPollView"] | null;
            five_hour?: components["schemas"]["WindowView"] | null;
            /** @description У провайдера нет пятичасового окна (например, план без этого лимита): счётчик скрывается. */
            five_hour_absent: boolean;
            /** @description Вход по машинам: у каждой машины он свой и в одну дату не сливается. */
            machine_credentials: components["schemas"]["MachineCredentialView"][];
            /** @description Сбросы лимитов по машинам. */
            machine_credits: components["schemas"]["MachineCreditsView"][];
            monthly?: components["schemas"]["WindowView"] | null;
            /**
             * @description Подпись тарифа подписки, например «Claude Max 20x» или «ChatGPT Plus»; `null` —
             *     источник тарифа не называл. Имя, заданное владельцем (`names` в `limit-display`),
             *     клиент ставит выше неё.
             */
            plan?: string | null;
            provider: string;
            status?: components["schemas"]["ProviderStatusView"] | null;
            /** @description Показания видимой именованной подписки Go. */
            subscription?: components["schemas"]["GoSubscriptionReading"];
            weekly?: components["schemas"]["WindowView"] | null;
            weekly_fable?: components["schemas"]["WindowView"] | null;
            weekly_reserve_active: boolean;
            /** @description Сброс недели, в окне которой включился резерв. */
            weekly_reserve_resets_at?: string | null;
        };
        PutDraft: {
            attachment_ids?: string[];
            /** Format: int64 */
            base_revision?: number;
            device_id?: string | null;
            text: string;
        };
        QrDecisionView: {
            state: components["schemas"]["QrState"];
        };
        QrPollBody: {
            after?: components["schemas"]["QrState"] | null;
            poll_token: string;
        };
        QrPollView: {
            session?: components["schemas"]["OwnerSessionView"] | null;
            /**
             * @description `expired` также значит «код не найден» и «сеанс уже выдан другому опросу»:
             *     устройство начинает заново.
             */
            state: components["schemas"]["QrState"];
        };
        /**
         * @description Карточка запроса на вход. Адрес, место и возраст кода видит хаб; устройство заявлено
         *     клиентом и показывается как «заявлено устройством: …».
         */
        QrRequestView: {
            /**
             * Format: int64
             * @description Сколько секунд назад код показан.
             */
            age_seconds: number;
            /** Format: date-time */
            created_at: string;
            /** Format: date-time */
            expires_at: string;
            /** @description `null` — адрес неизвестен. */
            ip?: string | null;
            /** @description Подпись по user agent и подсказкам клиента; заявлена клиентом. */
            label?: string | null;
            location?: components["schemas"]["SessionLocationView"] | null;
            /** @description Страна запроса известна и отличается от страны текущего сеанса. */
            other_country: boolean;
            user_agent?: string | null;
        };
        QrSecretBody: {
            /** @description Фрагмент ссылки из кода (после `#`). */
            secret: string;
        };
        QrStartBody: {
            /** @description Подсказки клиента для подписи устройства (как у входа по паролю). */
            device?: unknown;
        };
        QrStartView: {
            /** Format: date-time */
            expires_at: string;
            /** @description Токен опроса: только для `POST /qr/poll` этого устройства, в код не попадает. */
            poll_token: string;
            /** @description Содержимое QR: `{origin}/qr#<secret>`. */
            url: string;
        };
        /**
         * @description Состояние кода, как его видит опрашивающее устройство.
         * @enum {string}
         */
        QrState: "pending" | "scanned" | "approved" | "denied" | "expired";
        /** @description Элемент очереди для PWA, снимка и события. */
        QueueItemView: {
            /** Format: int32 */
            attempts: number;
            /** Format: uuid */
            child_id?: string | null;
            /** Format: date-time */
            created_at: string;
            detail: unknown;
            /** Format: date-time */
            expires_at: string;
            /** @description Назначенная подписка Go, если пара уже закреплена за элементом. */
            go_account?: string | null;
            /** @description Пара прямого запуска; у маршрута появляется только после старта. */
            harness?: string | null;
            /** Format: uuid */
            id: string;
            level?: string | null;
            model?: string | null;
            /** Format: date-time */
            not_before: string;
            /** Format: uuid */
            parent_id: string;
            /** Format: int64 */
            position: number;
            reason: string;
            result?: unknown;
            state: string;
            /** @description Тип задачи маршрута; `null` у прямого запуска. */
            task_type?: string | null;
            /** @description Запрошенный заголовок будущей сессии; `null` — автоназвание. */
            title?: string | null;
            /** Format: date-time */
            updated_at: string;
        };
        QueueView: {
            hold_reasons: components["schemas"]["HoldView"][];
            pause_reasons: components["schemas"]["PauseReason"][];
            /** Format: int32 */
            queued: number;
        };
        RangeResponse: {
            events: components["schemas"]["WireEvent"][];
            head: string;
        } | {
            resync_required: components["schemas"]["ResyncRequired"];
        };
        ReadBody: {
            seq: string;
        };
        ReauthPassword: {
            password: string;
        };
        RecoverySignIn: {
            device?: unknown;
            token: string;
        };
        RefreshView: {
            /** @description Провайдеры, чьим машинам отправлена просьба об опросе. */
            requested: string[];
            /** @description Те же просьбы по учётным записям: у провайдера их может быть несколько. */
            requested_accounts: components["schemas"]["RequestedAccount"][];
            /** Format: int64 */
            retry_after_secs: number;
        };
        /** @description Выключатель удалённой работы: принимает ли машина делегатов и команды других машин. */
        RemoteWorkBody: {
            accepts_remote_work: boolean;
        };
        RenamePasskey: {
            /** @description 1..64 символа. */
            name: string;
        };
        RenameSession: {
            /** @description До 64 символов; пустая строка снимает имя. */
            name: string;
        };
        ReorderSnippets: {
            ids: string[];
            project_key?: string;
            scope: string;
        };
        ReportError: {
            /** @description Готовая строка для карточки. */
            message: string;
            /** @description Код причины: `no_native_session`, `copy_failed`, `turn_timeout` и т. п. */
            reason: string;
        };
        /** @enum {string} */
        ReportState: "pending" | "ready" | "failed";
        /**
         * @description Вопрос или разрешение на том месте ленты, где агент его задал: открытый запрос
         *     стоит у поля ввода, решённый остаётся здесь и после перезагрузки.
         */
        RequestItemView: {
            created_at: string;
            created_seq: string;
            decision_payload?: unknown;
            /** Format: uuid */
            id: string;
            request_kind: string;
            request_payload: unknown;
            /**
             * Format: uuid
             * @description Откат, скрывший эту запись; пусто у видимой.
             */
            rewound_by?: string | null;
            state: string;
        };
        RequestView: {
            /** Format: uuid */
            conversation_id: string;
            created_at: string;
            decision_payload?: unknown;
            /** Format: uuid */
            execution_id: string;
            /** Format: int64 */
            generation: number;
            /** Format: uuid */
            id: string;
            kind: string;
            native_request_id: string;
            request_payload: unknown;
            state: string;
            updated_at: string;
            /** Format: uuid */
            winner_decision_id?: string | null;
        };
        RequestedAccount: {
            account: string;
            provider: string;
        };
        /**
         * @description Данные для показа владельцу перед подтверждением резерва: что именно тратится
         *     и какой остаток и срок сброса известны сейчас.
         */
        ReserveHoldDetails: {
            account: string;
            effective_model: string;
            pending: boolean;
            /** Format: int32 */
            reserve_remaining_pct: number;
            /** Format: int32 */
            reserve_used_pct: number;
            subscription: string;
            subscription_label: string;
            weekly_observed_at?: string | null;
            /** Format: double */
            weekly_remaining_pct?: number | null;
            weekly_resets_at?: string | null;
            /** Format: int32 */
            weekly_used_permille?: number | null;
        };
        /**
         * @description Идентичность показанного владельцу удержания резерва для действия фазы C:
         *     общий эпизод окна дополнен поколениями разговора и конкретной причины ожидания.
         */
        ReserveHoldProof: {
            account: string;
            /** Format: int64 */
            conversation_generation: number;
            /** Format: uuid */
            conversation_id: string;
            effective_model: string;
            /** Format: uuid */
            episode_id: string;
            /** Format: int64 */
            hold_generation: number;
            /** @description Информационно для карточки; подтверждение той же модели не меняет доказательство. */
            pending: boolean;
            subscription: string;
        };
        /**
         * @description Состояние действия резерва для разговора.
         * @enum {string}
         */
        ReserveHoldState: "ready" | "prepare_required" | "not_held";
        /** @description Ответ чтения и явной подготовки резерва; GET не пишет и не заводит эпизод. */
        ReserveHoldView: {
            /** Format: uuid */
            conversation_id: string;
            details?: components["schemas"]["ReserveHoldDetails"] | null;
            proof?: components["schemas"]["ReserveHoldProof"] | null;
            state: components["schemas"]["ReserveHoldState"];
        };
        /** @description Сброс лимитов, подаренный провайдером (сбросы Codex): когда сгорит. */
        ResetView: {
            /** @description Когда сброс сгорит; `null` — не сгорает. */
            expires_at?: string | null;
            /** @description Заголовок от провайдера; `null` — провайдер его не назвал. */
            title?: string | null;
        };
        /** @description Последнее разрешение псевдонима на машине. */
        ResolutionView: {
            /** @description Когда псевдоним сменил разрешение. */
            changed_at?: string | null;
            direction?: components["schemas"]["ModelDirection"] | null;
            /** @description Конкретная модель, например `claude-fable-5-2`. */
            model: string;
            observed_at: string;
            /** @description Прежнее разрешение, если псевдоним его сменил. */
            previous?: string | null;
        };
        ResolveOwnerLostOutcome: {
            requested: {
                /** Format: uuid */
                command_id: string;
            };
        } | {
            already_requested: {
                /** Format: uuid */
                command_id: string;
            };
        } | "not_owner_lost";
        /** @description Вложение сообщения, которое возвращается в поле ввода. */
        RestoreAttachment: {
            /** Format: uuid */
            attachment_id: string;
            image: boolean;
            mime: string;
            name: string;
            /**
             * @description Лежит в этой сессии: только такое можно приложить заново. Пересланное из другой
             *     сессии называется, но не прикладывается.
             */
            owned: boolean;
            sha256: string;
            /** Format: int64 */
            size: number;
        };
        RestoreMemoryBody: {
            /** @description Обязателен: `work` или `personal`. */
            domain?: string | null;
        };
        /**
         * @description Итог одноразового «Продолжить при сбросе».
         * @enum {string}
         */
        ResumeAtResetOutcome: "armed" | "already_armed";
        ResumeBody: {
            continue_queue?: boolean;
        };
        /** @enum {string} */
        ResyncReason: "cursor_too_old" | "cursor_ahead";
        ResyncRequired: {
            oldest_available_seq: string;
            reason: components["schemas"]["ResyncReason"];
        };
        /** @enum {string} */
        Retry: "safe_same_key" | "explicit_new_operation" | "after_condition" | "never";
        /**
         * @description Повтор запроса к модели, который сейчас идёт в фазе генерации. Нулевые значения
         *     воркера («нет» для статуса, потолка и ожидания) здесь пустые.
         */
        RetryEvidence: {
            /** Format: int32 */
            attempt: number;
            /** @description Одна из `canterlot_proto::RETRY_CATEGORIES`. */
            category: string;
            /**
             * Format: int64
             * @description Через сколько после начала фазы начнётся следующая попытка.
             */
            delay_ms: number;
            /** Format: int32 */
            http_status?: number | null;
            /** Format: int32 */
            max_retries?: number | null;
            /**
             * Format: int64
             * @description Сколько попытка ждала ответа, когда заголовков не было вовсе.
             */
            no_response_waited_ms?: number | null;
        };
        RevisionBody: {
            /**
             * Format: int64
             * @description Ревизия из последнего виденного клиентом состояния (как у PATCH).
             */
            base_revision: number;
        };
        RevokedView: {
            /** @description Отозванные сеансы, включая каскад. */
            revoked: string[];
        };
        /** @description Откат с историей и текстом, который лента не носит. */
        RewindDetail: components["schemas"]["RewindView"] & {
            /** @description История, которую получает агент. */
            excerpt: string;
            restore_text: string;
        };
        /** @description Что даст откат на этом сообщении и можно ли его сделать сейчас. */
        RewindPreview: {
            available: boolean;
            /**
             * Format: uuid
             * @description Ввод, по которому пройдёт разрез; пуст, если само сообщение не годится.
             */
            cut_input_id: string | null;
            /** Format: int64 */
            excerpt_bytes: number;
            git: components["schemas"]["GitSummary"];
            /** @description Голова ленты разговора: её и присылает создание. */
            head_seq: string;
            /**
             * Format: int64
             * @description Сколько сообщений и ответов скроется.
             */
            hidden_items: number;
            restore_attachments: components["schemas"]["RestoreAttachment"][];
            restore_text: string;
            /** @description Сообщение было влито в идущий ход: разрез перенесён на ввод, открывший ход. */
            snapped: boolean;
            truncated: boolean;
            unavailable_reason: components["schemas"]["RewindRefusal"] | null;
        };
        /**
         * @description Почему откатить нельзя.
         * @enum {string}
         */
        RewindRefusal: "side_chat" | "not_owner_input" | "not_delivered" | "input_rewound" | "steer_into_foreign_turn" | "rewind_unresolved" | "turn_running" | "queue_not_empty" | "unconfirmed_delivery" | "compaction_open" | "command_in_flight" | "secret_request_open" | "background_work" | "not_startable";
        /** @enum {string} */
        RewindState: "pending" | "dispatched" | "seeded" | "undone";
        /** @description Строка ленты «Откат». */
        RewindView: {
            created_at: string;
            created_seq: string;
            /**
             * Format: uuid
             * @description Ввод, по которому разрезано.
             */
            cut_input_id: string;
            /** Format: int64 */
            excerpt_bytes: number;
            /** @description Место разреза в ленте: скрыто всё отсюда до самой строки отката. */
            from_seq: string;
            git_summary: components["schemas"]["GitSummary"] | null;
            /**
             * Format: int64
             * @description Сколько сообщений и ответов скрыто: снято при создании и дальше не меняется.
             */
            hidden_items: number;
            /** Format: uuid */
            id: string;
            /**
             * Format: uuid
             * @description Сообщение, на котором нажали «Откатить сюда».
             */
            input_id: string;
            restore_attachments: components["schemas"]["RestoreAttachment"][];
            /** Format: int64 */
            restore_text_bytes: number;
            /**
             * Format: uuid
             * @description Откат, скрывший эту строку отката.
             */
            rewound_by?: string | null;
            state: components["schemas"]["RewindState"];
            truncated: boolean;
        };
        /** @description Выбор исполнителя по политике владельца вместо харнесса, модели и усилия в запросе. */
        RouteChoice: {
            level?: string | null;
            task_type: string;
        };
        RouteTarget: {
            level?: string | null;
            task_type: string;
        };
        /** @description Карточка отчёта в ленте родителя. */
        RoutineReportView: {
            /** @description Текст отчёта в Markdown: ответ копии на промпт расписания. */
            body?: string | null;
            /** Format: date-time */
            completed_at?: string | null;
            /**
             * Format: uuid
             * @description Разговор, в ленте которого лежит карточка.
             */
            conversation_id: string;
            /** Format: date-time */
            created_at: string;
            error?: components["schemas"]["ReportError"] | null;
            /** Format: uuid */
            id: string;
            /**
             * Format: uuid
             * @description Запуск расписания; пустой, если журнал запусков его уже убрал.
             */
            run_id?: string | null;
            /** Format: uuid */
            schedule_id: string;
            state: components["schemas"]["ReportState"];
            /** @description Заголовок из шаблона расписания; клиент показывает его как «Рутина · …». */
            title: string;
        };
        RoutingPolicyBody: {
            policy: components["schemas"]["Policy"] | null;
            /** Format: int64 */
            revision: number;
        };
        /** @description Политика владельца: `null` — встроенная; ответ всегда несёт и встроенную. */
        RoutingPolicyView: {
            builtin: components["schemas"]["Policy"];
            policy?: components["schemas"]["Policy"] | null;
            /** Format: int64 */
            revision: number;
        };
        /**
         * @description Предпросмотр выбора для типа задачи; `workdir` переопределяет каталог последней сессии.
         *     С `machine_id` это предпросмотр новой сессии владельца на этой машине: тот же выбор, что
         *     сделает создание с `route`.
         */
        RoutingPreviewBody: {
            go_intent?: components["schemas"]["GoIntentInput"] | null;
            /** @description Прямой предпросмотр конкретной модели без сохранённого типа задачи. */
            harness?: string | null;
            level?: string | null;
            /** Format: uuid */
            machine_id?: string | null;
            model?: string | null;
            /** @description Режим разрешений новой сессии; только вместе с `machine_id`, без него — `bypass`. */
            permission_mode?: string | null;
            task_type?: string | null;
            workdir?: string | null;
        };
        /** @description Решение маршрута и запас машины; та же форма, что у `route_preview`. */
        RoutingPreviewView: {
            considered: components["schemas"]["Considered"][];
            decision: components["schemas"]["Decision"];
            /** @description Публичная трасса выбора подписки Go: пара, цена, M, K, нагрузка и отказы. */
            go?: unknown;
            guard: components["schemas"]["GuardVerdict"];
            machine: components["schemas"]["MachineHeadroom"];
        };
        RunBody: {
            /**
             * Format: uuid
             * @description Повтор карточки отчёта: разговор карточки. Хаб запускает расписание, только если оно
             *     по-прежнему собирает отчёт по этой сессии, иначе отказ `schedule_invalid` по полю `target`.
             */
            report_conversation_id?: string | null;
            /** @description «Запустить в любом случае»: обходит проверки расписания. */
            run_anyway?: boolean;
        };
        /** @description Расход одного хода для строки цены под ответом. */
        RunCostView: {
            cache_hint?: components["schemas"]["CacheHint"] | null;
            limit?: components["schemas"]["RunLimit"] | null;
            /** Format: uuid */
            run_id: string;
            usage: components["schemas"]["ModelUsageView"][];
        };
        RunInfo: {
            /** Format: int32 */
            compactions?: number | null;
            context?: components["schemas"]["ContextInfo"] | null;
            /** Format: int64 */
            duration_ms?: number | null;
            /** Format: date-time */
            finished_at?: string | null;
            /** Format: uuid */
            input_id: string;
            limit?: components["schemas"]["RunLimit"] | null;
            parts: components["schemas"]["PartView"][];
            /** Format: uuid */
            run_id: string;
            /** @description Скорость ответа по моделям основного агента; пусто, если её нельзя выделить честно. */
            speed: components["schemas"]["ModelSpeed"][];
            /** Format: date-time */
            started_at: string;
            usage: components["schemas"]["ModelUsageView"][];
        };
        RunLimit: {
            exact: boolean;
            provider: string;
            /** Format: int32 */
            weekly_delta_permille: number;
        };
        /**
         * @description Слот очереди для клиента. Слот называет ввод (`inputs.id`), а блоки хода несут
         *     его команду (`input_command_id`); `command_id` связывает их. У стёртого ввода его нет.
         */
        RunSlot: "free" | {
            dispatching: {
                /** Format: int32 */
                attempt: number;
                /** Format: uuid */
                command_id?: string;
                /** Format: uuid */
                input_id: string;
            };
        } | {
            running: {
                /** Format: uuid */
                command_id?: string;
                /** Format: uuid */
                input_id: string;
            };
        };
        /** @enum {string} */
        RunState: "claimed" | "prechecking" | "started" | "skipped_precheck" | "skipped_limits" | "skipped_overlap" | "skipped_machine_offline" | "skipped_changed" | "missed" | "failed";
        /** @description Шаг хода обновления: когда и что сделала обновлялка. */
        RunStepView: {
            /** @description Время шага, RFC 3339. */
            at: string;
            /** @description Короткая строка шага обновлялки; журнал CLI сюда не попадает. */
            text: string;
        };
        /**
         * @description Запись хода обновления (схема 1) — ровно те поля, что отдаёт `/status` обновлялки.
         *     Незнакомое состояние и лишние поля читаются терпимо: запись новее этой версии хаба
         *     показывается как есть, а не теряется.
         */
        RunView: {
            /**
             * @description Машинный код причины отказа или сбоя; незнакомый отдаётся как есть. Известные:
             *     `pull_failed`, `timeout`, `helper_lost`, `restore_failed`, `file_missing`,
             *     `hub_unhealthy`, `service_failed`, `init_not_started`, `init_exit_3`, `init_failed`
             *     и коды отказа обновлялки.
             * @example pull_failed
             */
            error_code?: string | null;
            /** @description Конец хода, RFC 3339; `null`, пока ход идёт. */
            finished_at?: string | null;
            /** @description Установленная версия на момент заявки. */
            from: string;
            /** @description Контейнер helper, если обновлялка уже его запустила. */
            helper?: string | null;
            /** @description Номер хода. */
            id: string;
            /** @description Итог: `done`, `restored` или `failed`. */
            outcome?: string | null;
            /** @description Идентификатор заявки, по которому хаб связал ход со своим ключом. */
            request_id?: string | null;
            /**
             * Format: int64
             * @description Ревизия записи хода; растёт при изменении записи.
             */
            revision?: number | null;
            /**
             * Format: int32
             * @description Версия схемы записи; у записей без неё — 1.
             */
            schema?: number;
            /** @description Начало хода, RFC 3339. */
            started_at: string;
            /** @description Состояние хода; незнакомое значение отдаётся как есть. */
            state: string;
            /** @description Шаги хода: короткие строки обновлялки, не журнал и не вывод CLI. */
            steps?: components["schemas"]["RunStepView"][];
            /** @description Цель отказала после точки невозврата: автоматического отката не будет. */
            sticky_no_restore?: boolean;
            /** @description Целевая версия обновления. */
            target: string;
        };
        Schedule: {
            /** Format: int32 */
            catch_up_minutes: number;
            /** Format: date-time */
            created_at: string;
            cron: string;
            enabled: boolean;
            /** @description Публичный явно выбранный аккаунт; не подтверждение воркера. */
            go_account?: string | null;
            go_intent?: components["schemas"]["ScheduleGoIntentValue"] | null;
            /** Format: uuid */
            id: string;
            name: string;
            /** Format: date-time */
            next_fire_at: string;
            overlap: components["schemas"]["OverlapPolicy"];
            /** Format: uuid */
            owner_id: string;
            precheck?: string | null;
            /** Format: int32 */
            precheck_timeout_seconds: number;
            prompt: string;
            /** Format: int64 */
            revision: number;
            target: components["schemas"]["ScheduleTarget"];
            timezone: string;
            title_template: string;
            /** Format: date-time */
            updated_at: string;
        };
        ScheduleAutoCandidate: {
            effort: string;
            harness: string;
            label: string;
            model: string;
        };
        /** @enum {string} */
        ScheduleAutoOrigin: "owner" | "delegate";
        ScheduleAutoPreview: {
            /** @description Новый выбор для заданной цели. Лимиты проверяются при запуске. */
            candidates: components["schemas"]["ScheduleAutoCandidate"][];
            origin: components["schemas"]["ScheduleAutoOrigin"];
            /** @description Для сверки при сохранении. Сама по себе не даёт прав. */
            revision?: string | null;
            /** @description Сохранённые профили могут уже не иметь действующего допуска. */
            saved: components["schemas"]["ScheduleAutoCandidate"][];
        };
        ScheduleAutoPreviewBody: {
            /** Format: int64 */
            base_revision?: number | null;
            /**
             * Format: uuid
             * @description При правке обязательны оба поля. Для нового расписания оба отсутствуют.
             */
            schedule_id?: string | null;
            target: components["schemas"]["ScheduleTarget"];
        };
        ScheduleBody: {
            attachment_ids?: string[];
            content: components["schemas"]["ContentBlock"][];
            /** @description Устройство, отправившее текст из композера: свой `draft_changed` оно игнорирует. */
            device_id?: string | null;
            /** Format: date-time */
            run_at: string;
        };
        /** @description Значения по умолчанию для редактора расписаний. */
        ScheduleDefaults: {
            /** @description Пояс владельца из настроек пушей (IANA); без настройки — `Europe/Moscow`. */
            timezone: string;
        };
        /**
         * @description Публичное намерение именованного OpenCode Go в HTTP и MCP.
         *     Ручной выбор, управляемое Авто или Авто готовых профилей. Отсутствие
         *     поля или `null` означает прежний путь, а не Авто.
         */
        ScheduleGoIntentValue: {
            account: string;
            /** @enum {string} */
            kind: "explicit";
        } | {
            /** @enum {string} */
            kind: "auto";
        } | {
            /** @enum {string} */
            kind: "native_auto";
        };
        ScheduleRun: {
            /** Format: uuid */
            attempt_id?: string | null;
            /** Format: int64 */
            claimed_revision: number;
            /** Format: date-time */
            created_at: string;
            /** Format: int64 */
            delay_ms?: number | null;
            detail: unknown;
            /** Format: uuid */
            id: string;
            idempotency_key: string;
            /** Format: uuid */
            input_id?: string | null;
            manual: boolean;
            run_anyway: boolean;
            /** Format: uuid */
            schedule_id: string;
            /** Format: date-time */
            scheduled_at: string;
            /** Format: uuid */
            session_id?: string | null;
            /** Format: date-time */
            started_at?: string | null;
            state: components["schemas"]["RunState"];
        };
        ScheduleRunPage: {
            items: components["schemas"]["ScheduleRun"][];
            next_cursor?: string | null;
        };
        /** @description Цель запуска: новая сессия на машине, существующий разговор или отчёт из контекста сессии. */
        ScheduleTarget: {
            executor?: components["schemas"]["ExplicitExecutor"] | null;
            /** Format: uuid */
            group_id?: string | null;
            /** @enum {string} */
            kind: "new_session";
            /** Format: uuid */
            machine_id: string;
            permission_mode?: string | null;
            preset?: string | null;
            route?: components["schemas"]["RouteTarget"] | null;
            workdir: string;
        } | {
            /** Format: uuid */
            conversation_id: string;
            /** @enum {string} */
            kind: "existing_session";
        } | {
            /** Format: uuid */
            conversation_id: string;
            /** @enum {string} */
            kind: "session_report";
        };
        ScheduledMessage: {
            attachment_ids: string[];
            /** Format: int32 */
            attempts: number;
            content: components["schemas"]["ContentBlock"][];
            /** Format: uuid */
            conversation_id: string;
            /** Format: uuid */
            id: string;
            /** Format: uuid */
            input_id?: string | null;
            /** Format: date-time */
            run_at: string;
            state: components["schemas"]["JobState"];
        };
        /** @description Поиск по ответам агента и сообщениям ленты; новые первыми. */
        SearchBody: {
            /** Format: uuid */
            conversation_id?: string | null;
            /** @description `next_cursor` предыдущей страницы. */
            cursor?: string | null;
            harness?: string | null;
            kind?: components["schemas"]["SearchKind"] | null;
            /**
             * Format: int64
             * @description 1–50, по умолчанию 20.
             */
            limit?: number | null;
            /** @description Слова запроса, до 200 символов: кавычки ищут фразу, `-слово` исключает, `or` — любое. */
            q: string;
            /** Format: date-time */
            since?: string | null;
            /** Format: date-time */
            until?: string | null;
        };
        /**
         * @description Что искать: ответы агента, сообщения ленты или (без поля) и то и другое.
         * @enum {string}
         */
        SearchKind: "answers" | "messages";
        SearchPage: {
            hits: components["schemas"]["Hit"][];
            next_cursor: string | null;
            /**
             * Format: int64
             * @description Число совпадений, не больше 200.
             */
            total: number;
            /** @description Совпадений больше, чем `total`. */
            total_capped: boolean;
        };
        SecretRequestList: {
            items: components["schemas"]["SecretRequestView"][];
        };
        /** @description Ответ списка, ответа и отзыва. Поля значения здесь нет и быть не может. */
        SecretRequestView: {
            /** Format: uuid */
            conversation_id: string;
            /** Format: date-time */
            created_at: string;
            /** Format: date-time */
            expires_at?: string;
            /** Format: uuid */
            id: string;
            name: string;
            note?: string;
            path?: string;
            purpose: string;
            /** Format: int64 */
            revision: number;
            state: components["schemas"]["SecretState"];
            /** Format: date-time */
            updated_at: string;
        };
        /** @enum {string} */
        SecretState: "open" | "sending" | "delivered" | "declined" | "revoking" | "revoked" | "expired" | "lost" | "cancelled";
        SendNowOutcome: {
            requested: {
                /** Format: uuid */
                steer_command_id: string;
            };
        } | {
            already_requested: {
                /** Format: uuid */
                steer_command_id: string;
            };
        };
        SessionCatalogSkillView: {
            /** @description Имя навыка проекта из живого каталога; путь и описание сюда не идут. */
            name: string;
        };
        SessionCatalogView: {
            skills: components["schemas"]["SessionCatalogSkillView"][];
            /**
             * @description `ready` — имена достоверны (пустой список значит «навыков нет»);
             *     `busy` — чат занят или обновляется; `unavailable` — достоверного
             *     источника нет, и пустым списком это не подменяют.
             */
            status: components["schemas"]["SessionCatalogViewStatus"];
        };
        /** @enum {string} */
        SessionCatalogViewStatus: "ready" | "busy" | "unavailable";
        /**
         * @description Короткая сводка незавершённых задач разговора для шапки чата и строки списка.
         *     Считаются только задачи, видимые этому владельцу; завершённые в сводку не входят.
         */
        SessionJobsView: {
            /**
             * Format: int32
             * @description Процесс закончил, несущая собирает результаты.
             */
            collecting: number;
            /**
             * Format: int32
             * @description Несущая готовит исходники: команда ещё не выполнялась.
             */
            preparing: number;
            /**
             * Format: int32
             * @description Команда выполняется прямо сейчас.
             */
            running: number;
            /** @description Название единственной идущей задачи; пусто без названия и когда задач несколько. */
            title?: string | null;
            /**
             * Format: int32
             * @description Ждут запуска: раннера, места в очереди, отправки, аренды или повтора после прерывания.
             */
            waiting: number;
        };
        /**
         * @description Место по IP из локальной базы DB-IP: русские названия, где они есть, иначе английские.
         *     `local`: частная, петлевая, link-local или CGNAT сеть («локальная сеть»), остальные поля пусты.
         */
        SessionLocationView: {
            city?: string | null;
            country?: string | null;
            country_code?: string | null;
            local?: boolean;
            region?: string | null;
        };
        SessionUsageView: {
            /** @description Все делегаты в поддереве: живые потомки и свёрнутые после удаления. */
            delegates: components["schemas"]["UsageTotalsView"];
            /** @description Собственный расход сессии: субагенты внутри CLI уже входят в её ходы. */
            session: components["schemas"]["UsageTotalsView"];
        };
        SessionView: {
            activity_state: string;
            /** Format: uuid */
            conversation_id: string;
            title: string;
        };
        SessionsView: {
            /**
             * Format: int64
             * @description Сколько сессия лежит в корзине до окончательной уборки; `0` — уборка выключена.
             */
            trash_retention_secs: number;
        };
        SetPasswordBody: {
            /** @description Обязателен, если пароль уже задан. */
            current_password?: string | null;
            /** @description 10..1024 байт. */
            new_password: string;
        };
        /** @description Описание payload для OpenAPI: точный JSON-контракт карточке #200 задаёт `SettingsProposal`. */
        SettingsChangePayload: {
            /** @description Предлагаемое значение; у пресета — новый текст. Форма — как у `canterlot_settings`. */
            after: unknown;
            /** Format: int64 */
            base_revision: number;
            /** @description Текущее значение; у пресета — старый текст, у новой заготовки или расписания — `null`. */
            before: unknown;
            /** @description Только для `opencode_catalog`: значения worker.toml, когда машина их сообщила. */
            local?: unknown;
            /**
             * Format: uuid
             * @description Только для `opencode_catalog`: машина и её имя.
             */
            machine_id?: string | null;
            machine_name?: string | null;
            /** Format: int32 */
            models_after?: number | null;
            /**
             * Format: int32
             * @description Только для `opencode_catalog`: сколько моделей в каталоге сейчас и станет.
             */
            models_before?: number | null;
            /**
             * Format: uuid
             * @description Только для `preset`.
             */
            preset_id?: string | null;
            reason: string;
            /**
             * Format: uuid
             * @description Только для `schedule`: правка этого расписания; без поля создаётся новое.
             */
            schedule_id?: string | null;
            /**
             * @description `routing`, `whitelist`, `preset`, `provider_billing`, `limit_display`,
             *     `limit_thresholds`, `owner_reserve`, `hibernate`, `prompt_suggestions`,
             *     `agent_reminders`, `claude_auto_memory`, `dictation_terms`, `snippet`, `schedule`,
             *     `cloud_budget`, `cloud_block` или `opencode_catalog` — дискриминант
             *     `SettingsProposal`.
             */
            setting: string;
            /**
             * Format: uuid
             * @description Только для `snippet`: правка этой заготовки; без поля создаётся новая.
             */
            snippet_id?: string | null;
            /** @description Только для `preset`: название, под которым владелец узнает пресет. */
            title?: string | null;
        };
        SettingsPatch: {
            effort?: string | null;
            instruction_profile?: string | null;
            model?: string | null;
            permission_mode?: string | null;
        };
        SettingsView: {
            effective: components["schemas"]["EffectiveSettings"];
            pending: unknown;
            /** Format: int64 */
            rev: number;
        };
        /** @description Строка ответа на создание: `created=false` значит, что копия уже была. */
        SideView: {
            /** Format: uuid */
            conversation_id: string;
            created: boolean;
        };
        /**
         * @description Способ входа, создавший сеанс.
         * @enum {string}
         */
        SignInMethod: "password" | "passkey" | "qr" | "recovery";
        SignInView: {
            session: components["schemas"]["OwnerSessionView"];
        };
        SnapshotQueueView: {
            /** @description Ревизия пауз по лимиту для действия «Продолжить при сбросе». */
            auto_resume_arm_revision?: string;
            /** @description Ревизия удержаний по исчерпанной квоте для действия «Не продолжать». */
            auto_resume_cancel_revision?: string;
            hold_reasons: components["schemas"]["HoldView"][];
            /** @description Причины, требующие ручного продолжения Pi. У старых снимков поле отсутствует. */
            manual_pi_pauses?: components["schemas"]["ManualPiPauseView"][];
            pause_reasons: components["schemas"]["PauseReason"][];
            queued: components["schemas"]["InputView"][];
            run_slot: components["schemas"]["RunSlot"];
        };
        Snapshot_ConversationSnapshot: {
            cursor: string;
            data: {
                /** @description Взведённые и недавние завершившиеся будильники разговора. */
                alarms: components["schemas"]["AlarmView"][];
                background: components["schemas"]["BackgroundTaskView"][];
                context?: components["schemas"]["ContextSnapshot"] | null;
                continuation?: components["schemas"]["ContinuationView"] | null;
                detail: components["schemas"]["ConversationDetail"];
                draft?: components["schemas"]["DraftView"] | null;
                goal?: components["schemas"]["GoalView"] | null;
                history: components["schemas"]["HistoryPage"];
                /** @description Незавершённые задачи на месте этого разговора: короткая сводка для шапки чата. */
                jobs: components["schemas"]["SessionJobsView"];
                nudge?: components["schemas"]["NudgeRuleView"] | null;
                nudge_events: components["schemas"]["NudgeEventView"][];
                /** @description Незавершённые запросы по времени создания: открытые, с сохранённым и с передаваемым агенту решением. */
                open_requests: components["schemas"]["RequestView"][];
                prompt_suggestion?: components["schemas"]["PromptSuggestionView"] | null;
                queue: components["schemas"]["SnapshotQueueView"];
                /** @description Открытые карточки рутин: отчёт собирается, готов или не собран. Не ввод и не блок ленты. */
                routine_reports: components["schemas"]["RoutineReportView"][];
                scheduled: components["schemas"]["ScheduledMessage"][];
                /** @description Очередь запусков этого разговора: ожидающие и недавно завершённые. */
                spawn_queue: components["schemas"]["QueueItemView"][];
                /** @description Списки задач агента по дорожкам, основной агент первым. */
                todos: components["schemas"]["TodoListView"][];
            };
            scope: string;
        };
        Snapshot_ListSnapshot: {
            cursor: string;
            data: {
                /**
                 * @description Открытые карточки облачных окон из служебного разговора: приходят через requests,
                 *     хотя сам разговор не чат и в списке сессий не показан.
                 */
                cloud_cards: components["schemas"]["RequestView"][];
                counts: components["schemas"]["Counts"];
                groups: components["schemas"]["Group"][];
                items: components["schemas"]["ListItem"][];
                limits: components["schemas"]["ProviderView"][];
                /**
                 * @description Задачи досок плана корневых оркестраторов вне архива и корзины; готовые и
                 *     отменённые — за 7 дней, не больше 50 оркестраторов. Снимок заменяет набор целиком.
                 */
                plan_tasks: components["schemas"]["PlanTask"][];
                presets: components["schemas"]["PresetSummary"][];
                truncated: boolean;
            };
            scope: string;
        };
        Snapshot_MachinesSnapshot: {
            cursor: string;
            data: {
                items: components["schemas"]["MachineView"][];
            };
            scope: string;
        };
        /** @description Кусок фрагмента; `hit` — совпавшее слово, клиент его подсвечивает. HTML сервер не шлёт. */
        SnippetSegment: {
            hit: boolean;
            text: string;
        };
        SnoozeBody: {
            /**
             * Format: date-time
             * @description Абсолютное время возврата в UTC.
             */
            until: string;
        };
        /** @description Источник задачи для клиентов: имя каталога и короткая ревизия, не полный локальный путь. */
        SourceView: {
            repo: string;
            rev: string;
        };
        SpawnQueueActionView: {
            go_account?: string | null;
            harness?: string | null;
            model?: string | null;
            /** Format: uuid */
            queue_id: string;
            /** Format: uuid */
            session_id?: string | null;
            status: string;
            title?: string | null;
        };
        SpawnQueueView: {
            items: components["schemas"]["QueueItemView"][];
        };
        /** @description Структурный отказ «Запустить сейчас»: код, сообщение и состояние элемента. */
        SpawnRefusal: {
            code: components["schemas"]["SpawnRefusalCode"];
            message: string;
            /**
             * Format: date-time
             * @description Когда элемент снова попробуют запустить (`queued`).
             */
            retry_at?: string;
            /** @description Состояние элемента после отказа: `queued`, `failed`, `cancelled` или `expired`. */
            state: string;
        };
        /**
         * @description Код отказа «Запустить сейчас». Замкнутое перечисление: `details.spawn_refusal.code`
         *     не превращается в свободный текст. Значения совпадают с кодами инструментов запуска
         *     и состояниями элемента очереди.
         * @enum {string}
         */
        SpawnRefusalCode: "not_in_whitelist" | "permission_mode_too_wide" | "machine_unavailable" | "capability_missing" | "no_executor_available" | "invalid_arguments" | "harness_unknown" | "model_unknown" | "effort_not_allowed" | "workdir_not_allowed" | "domain_mismatch" | "remote_work_disabled" | "profile_unknown" | "conversation_closed" | "queue_full" | "rate_limited" | "machine_busy" | "parent_stopped" | "parent_archived" | "cancelled" | "expired" | "job_failed" | "internal_error" | "unknown";
        SpeedStats: {
            /**
             * Format: int64
             * @description Медиана по ходам.
             */
            first_token_ms?: number | null;
            /**
             * Format: int64
             * @description Ходы, по которым посчитана скорость генерации.
             */
            runs: number;
            /**
             * Format: double
             * @description Медиана по ходам.
             */
            tokens_per_second?: number | null;
        };
        /** @enum {string} */
        SpendOutcome: "continued" | "already_continued" | "not_held";
        StartedExecution: {
            /** Format: uuid */
            command_id: string;
            /** Format: uuid */
            execution_id: string;
            /** Format: int64 */
            generation: number;
        };
        StopBody: {
            force?: boolean;
        };
        StopExecutionOutcome: {
            requested: {
                /** Format: uuid */
                command_id: string;
                force: boolean;
            };
        } | {
            already_requested: {
                /** Format: uuid */
                command_id: string;
            };
        } | "nothing_to_stop" | "owner_lost";
        StopOutcome: {
            requested: {
                /** Format: uuid */
                interrupt_command_id?: string | null;
                /** Format: uuid */
                withdraw_command_id?: string | null;
            };
        };
        SubagentRef: {
            model: string;
            name: string;
        };
        SubmitBody: {
            attachment_ids?: string[];
            content: components["schemas"]["ContentBlock"][];
            /** @description Устройство, отправившее текст из композера: свой `draft_changed` оно игнорирует. */
            device_id?: string | null;
            go_intent?: components["schemas"]["GoIntentInput"] | null;
            /** Format: uuid */
            retry_of?: string | null;
        };
        SubmittedInput: {
            /** Format: uuid */
            command_id: string;
            /** @description Назначенная публичная подписка Go; пусто у прежнего пути. */
            go_account?: string | null;
            /** @description Воркер уже подтвердил старт назначенной подписки. */
            go_confirmed?: boolean;
            /** Format: uuid */
            input_id: string;
            /** Format: int64 */
            input_seq: number;
            state: components["schemas"]["InputState"];
        };
        Subscription: {
            /** @description У подписки есть день оплаты, который вводит владелец. */
            billing: boolean;
            id: string;
            label: string;
            short_label: string;
            /** @description Ключ логотипа PWA (`web/src/lib/vendors/logos/<vendor>.svg`). */
            vendor: string;
            windows: components["schemas"]["LimitWindowKind"][];
        };
        SubscriptionList: {
            subscriptions: components["schemas"]["Subscription"][];
        };
        /** @description Закрытая форма изменения: неизвестные поля и приведение типов отклоняются. */
        SuggestionConsentBody: {
            enabled: boolean;
            /**
             * Format: int64
             * @description Ревизия, которую видел владелец; 0 — строки ещё нет.
             */
            expected_revision: number;
            /**
             * Format: int32
             * @description Подтверждение предупреждения о цене и полном контексте; обязательно при включении.
             */
            notice_version?: number | null;
        };
        /** @description Ответ несёт только явные метаданные согласия: ни текста, ни данных владельца. */
        SuggestionConsentView: {
            enabled: boolean;
            /** @description `pi`, `codex` или `opencode`. */
            harness: string;
            /**
             * Format: int32
             * @description Принятая версия предупреждения; `null`, пока подсказки ни разу не включали.
             */
            notice_version?: number | null;
            /**
             * Format: int32
             * @description Действующая версия предупреждения, которую принимают перед включением.
             */
            required_notice_version: number;
            /**
             * Format: int64
             * @description 0 — строки ещё нет.
             */
            revision: number;
        };
        /** @enum {string} */
        TargetKind: "input" | "block";
        /** @description Тип задачи: русское название для PWA и упорядоченные кандидаты. */
        TaskType: {
            candidates: components["schemas"]["Candidate"][];
            /**
             * Format: int64
             * @description Ожидаемая длительность задачи в минутах: по ней прогноз решает, хватит ли лимита.
             */
            expected_minutes?: number;
            isolated?: boolean | null;
            preset?: string | null;
            title: string;
        };
        Term: {
            pattern: string;
            replacement: string;
        };
        TermsBody: {
            terms: components["schemas"]["Term"][];
        };
        /**
         * @description Насколько прогон свеж относительно коммитов хода.
         * @enum {string}
         */
        TestFreshness: "fresh" | "stale" | "unknown";
        /** @description Сводка одного прогона. Нулевые счётчики, кроме `passed`, в текст не попадают. */
        TestSummary: {
            /** Format: int32 */
            did_not_run: number;
            /** Format: int64 */
            duration_ms?: number | null;
            /** Format: int32 */
            failed: number;
            /** Format: int32 */
            flaky: number;
            freshness: components["schemas"]["TestFreshness"];
            /** Format: int32 */
            passed: number;
            /**
             * Format: date-time
             * @description Время блока результата, в котором нашлась сводка.
             */
            ran_at: string;
            /** Format: int32 */
            skipped: number;
            /** @description Короткий хеш первого коммита хода после прогона; `None`, если такого нет. */
            stale_before?: string | null;
            /** Format: int32 */
            timed_out: number;
            /** @description `nextest`, `playwright` или `vitest`. */
            tool: string;
        };
        TimelineItem: (components["schemas"]["InputView"] & {
            /** @enum {string} */
            kind: "input";
        }) | (components["schemas"]["BlockView"] & {
            /** @enum {string} */
            kind: "block";
        }) | (components["schemas"]["RequestItemView"] & {
            /** @enum {string} */
            kind: "request";
        }) | (components["schemas"]["CompactionView"] & {
            /** @enum {string} */
            kind: "compaction";
        }) | (components["schemas"]["ModelChangeView"] & {
            /** @enum {string} */
            kind: "model_change";
        }) | (components["schemas"]["BranchView"] & {
            /** @enum {string} */
            kind: "branch";
        }) | (components["schemas"]["RewindView"] & {
            /** @enum {string} */
            kind: "rewind";
        });
        TodoItemView: {
            status: components["schemas"]["TodoStatus"];
            text: string;
        };
        TodoListView: {
            items: components["schemas"]["TodoItemView"][];
            /**
             * Format: uuid
             * @description Блок вызова субагента; у основного агента `null`.
             */
            lane_block_id?: string | null;
            /**
             * Format: int64
             * @description Сколько пунктов не поместилось в запись воркера.
             */
            omitted: number;
            /**
             * Format: int64
             * @description Растёт с каждым принятым обновлением дорожки.
             */
            revision: number;
            /**
             * Format: uuid
             * @description Откат, отгородивший исполнение, записавшее список; `null` — список текущий.
             */
            rewound_by?: string | null;
        };
        /** @enum {string} */
        TodoStatus: "pending" | "in_progress" | "completed" | "cancelled";
        /** @enum {string} */
        UnknownLimits: "allow" | "skip";
        Update: {
            auto_mode: boolean;
            /** Format: int64 */
            base_revision: number;
            /** Format: int64 */
            monthly_budget_kopecks: number;
        };
        UpdateMemoryBody: {
            body?: string | null;
            /** @description Обязателен: `work` или `personal`. */
            domain?: string | null;
            /**
             * Format: int32
             * @description Версия, с которой правят; при расхождении `409 version_conflict`.
             */
            expected_version?: number | null;
            force_secret_warning?: boolean | null;
            kind?: string | null;
            level?: string | null;
            /** @description Проект для перевода записи на уровень проекта. */
            project?: string | null;
            subject?: string | null;
            /** @description Срок действия; `null` снимает срок, отсутствие поля оставляет как было. */
            valid_until?: string | null;
        };
        UpdatePage: {
            items: components["schemas"]["UpdateView"][];
            next_cursor: string | null;
        };
        UpdateSnippetBody: {
            /** Format: int64 */
            base_revision: number;
            body?: string | null;
            /** Format: int32 */
            position?: number | null;
            title?: string | null;
        };
        UpdateView: {
            created_at: string;
            harness: string;
            /** Format: uuid */
            id: string;
            kind: string;
            /** @description Имя машины из каталога владельца. */
            machine: string;
            payload: unknown;
            /** @description Команда обновления для видов версий; хаб её не выполняет. */
            update_command?: string | null;
        };
        /** @description Состояние обновлялки. Пока связи с ней нет, кнопки нет. */
        UpdaterView: {
            available: boolean;
            current?: components["schemas"]["RunView"] | null;
            last?: components["schemas"]["RunView"] | null;
            /** @description Время снимка обновлялки по серверу, RFC 3339. */
            observed_at?: string | null;
            /** @description Почему кнопки нет; `not_enabled` — обновлялка не включена в `COMPOSE_FILE`. */
            reason?: string | null;
            /**
             * Format: int64
             * @description Ревизия последней записи обновлялки; отсутствует у старой обновлялки.
             */
            revision?: number | null;
            run?: components["schemas"]["RunView"] | null;
        };
        /** @description Ответ `GET /api/v1/hub-release`. */
        UpdatesView: {
            /** @description `on` — хаб проверяет выпуски, `off` — нет. */
            check: string;
            /** @description Код последней неудачной проверки; удачная его стирает. */
            check_error?: string | null;
            /** @description Время последней попытки проверки, RFC 3339. */
            checked_at?: string | null;
            /** @description Версия этого хаба. */
            current: string;
            latest?: components["schemas"]["LatestRelease"] | null;
            /**
             * Format: int32
             * @description Сколько сессий идёт: их прервёт остановка стека при обновлении.
             */
            running_sessions: number;
            updater: components["schemas"]["UpdaterView"];
        };
        UploadOffer: {
            /** Format: int64 */
            offset: number;
            /** Format: int64 */
            upload_chunk_bytes: number;
        };
        UsageDay: {
            /** @description Учётная запись провайдера, на которой шли ходы. */
            account: string;
            agent: string;
            /** Format: int64 */
            cache_read_tokens: number;
            /** Format: int64 */
            cache_write_tokens: number;
            /** Format: uuid */
            conversation_id: string;
            /** Format: date */
            day: string;
            /** Format: int64 */
            input_tokens: number;
            model: string;
            /** Format: int64 */
            output_tokens: number;
            /** Format: int64 */
            overlapped_runs: number;
            provider: string;
            /** Format: int64 */
            runs: number;
            /** Format: int64 */
            weekly_delta_permille: number;
        };
        UsageTotalsView: {
            /** Format: int64 */
            cache_read_tokens: number;
            /** Format: int64 */
            cache_write_tokens: number;
            /** Format: int64 */
            cost_micro_usd: number;
            /** Format: int64 */
            input_tokens: number;
            models: components["schemas"]["ModelUsageView"][];
            /** Format: int64 */
            output_tokens: number;
            /** Format: int64 */
            turns: number;
            /**
             * Format: int64
             * @description Ходы, у которых хотя бы по одной модели цена неизвестна или известна лишь частично:
             *     известная часть в сумму ниже входит, поэтому при таких ходах сумма — нижняя граница.
             */
            unknown_cost_turns: number;
        };
        WatchView: {
            hotspots: components["schemas"]["HotspotView"][];
            leaked: components["schemas"]["LeakedView"][];
            observed_at: string;
            /** Format: int32 */
            unleased_count: number;
        };
        WhitelistBody: {
            /** @description `null` возвращает встроенный список; поле обязательно, чтобы пустое тело его не сбрасывало. */
            entries: components["schemas"]["WhitelistEntry"][] | null;
        };
        WhitelistEntry: {
            harness: string;
            model: string;
        };
        WhitelistView: {
            default_entries: components["schemas"]["WhitelistEntry"][];
            entries: components["schemas"]["WhitelistEntry"][];
            is_default: boolean;
        };
        WindowList: {
            /**
             * @description Облако настроено на хабе (`[runners.cloud]`): без него окна не создаются и форма
             *     запуска в PWA не показывается.
             */
            configured: boolean;
            /** @description Живые окна и последние 20 законченных, новые первыми. */
            items: components["schemas"]["CloudWindowView"][];
            /** Format: date-time */
            provider_block_at?: string | null;
            /**
             * @description Код блока провайдера, пока он стоит: новые окна не создаются, пока владелец не снимет
             *     блок. Пусто, когда блока нет.
             */
            provider_block_code?: string | null;
        };
        /**
         * @description Явный статус окна из прямого снимка OpenCode Go.
         * @enum {string}
         */
        WindowStatusView: "ok" | "rate_limited";
        WindowView: {
            forecast?: components["schemas"]["ForecastView"] | null;
            observed_at: string;
            resets_at?: string | null;
            status?: components["schemas"]["WindowStatusView"] | null;
            /** Format: double */
            used_pct: number;
            /** Format: int32 */
            used_permille: number;
        };
        WireEvent: {
            committed_at: string;
            committed_at_from: string;
            /** Format: uuid */
            conversation_id?: string | null;
            /** Format: uuid */
            correlation_id: string;
            /** Format: uuid */
            execution_id?: string | null;
            /** Format: uuid */
            id: string;
            kind: string;
            payload: unknown;
            scope: string;
            scope_seq: string;
            scope_seq_from: string;
            /** Format: int32 */
            v: number;
        };
        Workdirs: {
            workdirs: string[];
        };
        /** @description Рабочая копия делегированной сессии: остальное из `conversations.worktree` хабу для себя. */
        WorktreeView: {
            branch: string;
            path: string;
            state: string;
        };
        WsView: {
            /** Format: int64 */
            delta_window_ms: number;
            path: string;
            protocol: string;
        };
    };
    responses: never;
    parameters: never;
    requestBodies: never;
    headers: never;
    pathItems: never;
}
export type $defs = Record<string, never>;
export interface operations {
    get__api_v1_agent_reminder_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Напоминания агентам о плане и списке задач */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AgentReminderSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_agent_reminder_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["AgentReminderSettings"];
            };
        };
        responses: {
            /** @description Настройка сохранена; действует со следующей выдачи ввода */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AgentReminderSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_attachments: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NewAttachment"];
            };
        };
        responses: {
            /** @description Вложение создано, загрузка с нулевого смещения */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["CreatedAttachment"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_attachments__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Вложение */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AttachmentRecord"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_attachments__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Загрузка отменена или неиспользованное вложение удалено */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_attachments__id__complete: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        /** @description Необязательное тело */
        requestBody: {
            content: {
                "application/json": components["schemas"]["CompleteBody"];
            };
        };
        responses: {
            /** @description Содержимое проверено, надёжно опубликовано, вложение готово */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AttachmentRecord"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_attachments__id__content: {
        parameters: {
            query?: never;
            header?: {
                /** @description Один байтовый диапазон: bytes=a-b, bytes=a- или bytes=-n; несколько диапазонов и неверная запись игнорируются */
                Range?: string | null;
                /** @description Сильный ETag: при другом ETag диапазон игнорируется и отдаётся весь файл */
                "If-Range"?: string | null;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Содержимое готового вложения: проверенная картинка показывается на месте, ролик (mp4, quicktime, webm с верной сигнатурой) отдаётся своим типом для плеера, остальное скачивается; имя файла в Content-Disposition */
            200: {
                headers: {
                    /** @description Всегда bytes */
                    "Accept-Ranges"?: string;
                    /** @description SHA-256 содержимого в кавычках */
                    ETag?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/octet-stream": components["schemas"]["BinaryContent"];
                };
            };
            /** @description Запрошенный диапазон; те же заголовки, что у полного ответа */
            206: {
                headers: {
                    /** @description bytes первый-последний/размер */
                    "Content-Range"?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/octet-stream": components["schemas"]["BinaryContent"];
                };
            };
            /** @description Содержимое не изменилось: отдаётся при совпадении If-None-Match */
            304: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Диапазон целиком за пределами файла */
            416: {
                headers: {
                    /** @description bytes *\/размер */
                    "Content-Range"?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    head__api_v1_attachments__id__content: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Принятое смещение загрузки */
            200: {
                headers: {
                    /** @description Объявленный размер */
                    "Upload-Length"?: number;
                    /** @description Принятые байты */
                    "Upload-Offset"?: number;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_attachments__id__content: {
        parameters: {
            query?: never;
            header: {
                /** @description Смещение, с которого продолжается загрузка */
                "Upload-Offset": number;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        /** @description Не больше upload_chunk_bytes */
        requestBody: {
            content: {
                "application/octet-stream": components["schemas"]["BinaryContent"];
            };
        };
        responses: {
            /** @description Часть принята */
            204: {
                headers: {
                    /** @description Принятые байты */
                    "Upload-Offset"?: number;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_attachments__id__preview: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Уменьшенный показ картинки: JPEG не больше 1024 по длинной стороне; анимация отдаётся как есть; у не-картинок показа нет */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "image/jpeg": components["schemas"]["BinaryContent"];
                };
            };
            /** @description Показ не изменился: отдаётся при совпадении If-None-Match */
            304: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_logout: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сеанс завершён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RevokedView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_auth_methods: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Способы входа */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MethodsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_passkey_finish: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasskeySignIn"];
            };
        };
        responses: {
            /** @description Вход выполнен; Set-Cookie сеанса и устройства */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SignInView"];
                };
            };
            /** @description invalid_credentials */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_passkey_start: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasskeyStartBody"];
            };
        };
        responses: {
            /** @description Опции для navigator.credentials.get() */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeyChallengeView"];
                };
            };
            /** @description no_passkeys или passkeys_unavailable */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_auth_passkeys: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Ключи доступа владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeysView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_passkeys_register_finish: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasskeyRegisterFinish"];
            };
        };
        responses: {
            /** @description Ключ добавлен */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeyView"];
                };
            };
            /** @description invalid_request: имя */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description passkey_rejected или reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_passkeys_register_start: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasskeyStartBody"];
            };
        };
        responses: {
            /** @description Опции для navigator.credentials.create() */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeyChallengeView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description passkeys_unavailable */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_auth_passkeys__id_: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Ключ удалён; оставшиеся ключи */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeysView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ключа нет */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_auth_passkeys__id_: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RenamePasskey"];
            };
        };
        responses: {
            /** @description Имя сохранено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeyView"];
                };
            };
            /** @description invalid_request */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ключа нет */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_auth_password: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SetPasswordBody"];
            };
        };
        responses: {
            /** @description Пароль сохранён; отозванные сеансы */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RevokedView"];
                };
            };
            /** @description session_revoked: сеанс завершён, пока шла проверка */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description wrong_password или reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description version_conflict: пароль уже сменён другим запросом */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_password: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasswordSignIn"];
            };
        };
        responses: {
            /** @description Вход выполнен; Set-Cookie сеанса и устройства */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SignInView"];
                };
            };
            /** @description invalid_credentials */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts, details.retry_after_seconds */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_qr_approve: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["QrSecretBody"];
            };
        };
        responses: {
            /** @description Вход разрешён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["QrDecisionView"];
                };
            };
            /** @description qr_approvals_exhausted: этот сеанс уже подтвердил 5 живых входов */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description qr_expired */
            410: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_qr_deny: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["QrSecretBody"];
            };
        };
        responses: {
            /** @description Вход отклонён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["QrDecisionView"];
                };
            };
            /** @description qr_expired */
            410: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_qr_inspect: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["QrSecretBody"];
            };
        };
        responses: {
            /** @description Запрос на вход */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["QrRequestView"];
                };
            };
            /** @description qr_expired: кода нет, он истёк или уже решён */
            410: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_qr_poll: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["QrPollBody"];
            };
        };
        responses: {
            /** @description Состояние кода; при approved — Set-Cookie сеанса */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["QrPollView"];
                };
            };
            /** @description too_many_attempts: в этом процессе хаба уже ждут 8 опросов или 3 опроса с той же корзины адресов */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_qr_start: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["QrStartBody"];
            };
        };
        responses: {
            /** @description Код создан */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["QrStartView"];
                };
            };
            /** @description too_many_attempts, details.retry_after_seconds */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_reauth_passkey_finish: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasskeyReauthFinish"];
            };
        };
        responses: {
            /** @description Сеанс свеж */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["FreshView"];
                };
            };
            /** @description passkey_rejected */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_reauth_passkey_start: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PasskeyStartBody"];
            };
        };
        responses: {
            /** @description Опции для navigator.credentials.get() */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PasskeyChallengeView"];
                };
            };
            /** @description no_passkeys или passkeys_unavailable */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_reauth_password: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ReauthPassword"];
            };
        };
        responses: {
            /** @description Сеанс свеж */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["FreshView"];
                };
            };
            /** @description wrong_password */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_recovery: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RecoverySignIn"];
            };
        };
        responses: {
            /** @description Вход выполнен; Set-Cookie сеанса и устройства */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SignInView"];
                };
            };
            /** @description invalid_credentials: токен неизвестен, использован или истёк */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description too_many_attempts */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_auth_sessions: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Живые сеансы */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OwnerSessionsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_auth_sessions_revoke_others: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Остальные сеансы завершены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RevokedView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_auth_sessions__id_: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сеанс завершён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RevokedView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Живого сеанса нет */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_auth_sessions__id_: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RenameSession"];
            };
        };
        responses: {
            /** @description Имя сохранено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OwnerSessionView"];
                };
            };
            /** @description Живого сеанса нет */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_auth_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["AuthSettingsBody"];
            };
        };
        responses: {
            /** @description Настройки сохранены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AuthSettingsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_bookmarks: {
        parameters: {
            query?: {
                /** @description 1–100, по умолчанию 50. */
                limit?: number;
                /** @description `next_cursor` предыдущей страницы. */
                cursor?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Избранное владельца, новые закладки первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BookmarkPage"];
                };
            };
            /** @description Неверный курсор или размер страницы */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_claude_auto_memory_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Встроенная память Claude: on или off */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ClaudeAutoMemorySettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_claude_auto_memory_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ClaudeAutoMemorySettings"];
            };
        };
        responses: {
            /** @description Настройка сохранена; действует на сессии после их перезапуска */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ClaudeAutoMemorySettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_cloud_budget: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Бюджет облака: месяц, расход, остаток, режим, ревизия, блок и профили со ставками часа */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BudgetView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_cloud_budget: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["Update"];
            };
        };
        responses: {
            /** @description Новая ревизия настроек */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BudgetView"];
                };
            };
            /** @description Настройки изменились с другого устройства */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_cloud_budget_clear_block: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Блок снят (или его не было) */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_cloud_proposals: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProposeBody"];
            };
        };
        responses: {
            /** @description Карточка создана: владелец решает отдельно */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Opened"];
                };
            };
            /** @description Облако выключено, есть живое окно или открытая карточка */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_cloud_windows: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Окна облачных машин раннеров: живые и последние 20 законченных, со ставками и расходом в копейках */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["WindowList"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_cloud_windows__id__delete: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Окно */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Удаление принято: раннер отзывается, машину и её диск удаляет служба окон и подтверждает конец оплаты полными списками каталога */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["DeleteWindowResult"];
                };
            };
            /** @description Окна нет */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_config: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Настройки для клиента */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConfigView"];
                };
            };
            /** @description Нет сеанса */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_continuation_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Автоматическое продолжение после временной ошибки API */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ContinuationSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_continuation_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ContinuationSettings"];
            };
        };
        responses: {
            /** @description Настройка сохранена; ожидающее продолжение после выключения или смены настройки не срабатывает */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ContinuationSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations: {
        parameters: {
            query?: {
                /** @description Короткий курсор без списка просмотренных сессий. Повторы по id убирает клиент. */
                compact?: boolean;
                /** @description all, pinned, archived, trashed, `group:<uuid>` или `children:<uuid>` для прямых потомков. */
                filter?: string;
                q?: string;
                cursor?: string;
                limit?: number;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Список сессий */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ListPage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CreateBody"];
            };
        };
        responses: {
            /** @description Сессия создана */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Created"];
                };
            };
            /** @description Нет машины или неизвестный тип задачи маршрута */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машина не готова; machine_busy — сессию по маршруту не пускает страж машины */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Отказ каталога или no_executor_available маршрута */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations_go_native: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NativeStartBody"];
            };
        };
        responses: {
            /** @description Новая пустая сессия сохранена; запуск воркером ещё не подтверждён */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NativeStartReceipt"];
                };
            };
            /** @description Неподдерживаемые поля или неверный выбор */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Нет сеанса владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Запрос не прошёл проверку CSRF */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машина не найдена */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Запуск закрыт, выбор устарел, машина не готова или ключ занят другим запросом */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Рабочая папка или режим разрешений не разрешены */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Хаб недоступен для записи */
            503: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations_go_native_auto: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NativeAutoBody"];
            };
        };
        responses: {
            /** @description Подписка выбрана, пустая сессия сохранена. Запуск ещё не подтверждён */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NativeAutoReceipt"];
                };
            };
            /** @description Неподдерживаемые параметры выбора */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Нет сеанса владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Запрос не прошёл проверку CSRF */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машина не найдена */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Нет подходящей пары, запуск закрыт или ключ занят другим запросом */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Недопустимый каталог или режим разрешений */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Хаб недоступен для записи */
            503: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations_go_native_auto_preview: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NativeAutoBody"];
            };
        };
        responses: {
            /** @description Предварительный выбор без создания сессии и резерва */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NativeAutoPreview"];
                };
            };
            /** @description Неподдерживаемые параметры выбора */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Нет сеанса владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Запрос не прошёл проверку CSRF */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машина не найдена */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Выбор недоступен */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Недопустимый каталог или режим разрешений */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Хаб недоступен */
            503: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия удалена; повтор с тем же ключом даёт тот же ответ */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description not_found или conversation_deleted */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description conversation_live: исполнение не остановлено; worktree_not_removed: рабочая копия ещё на машине */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_conversations__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["Attributes"];
            };
        };
        responses: {
            /** @description Атрибуты изменены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__accept: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["AcceptBody"];
            };
        };
        responses: {
            /** @description Приём результата делегированной сессии начат */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AcceptView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__alarms: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Будильники разговора */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AlarmList"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__alarms__alarm_id_: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Разговор */
                id: string;
                /** @description Будильник */
                alarm_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Будильник отменён или уже завершён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["AlarmView"];
                };
            };
            /** @description Будильник не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__auto_resume: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Одноразовое продолжение взведено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ResumeAtResetOutcome"];
                };
            };
            /** @description Нет паузы лимита */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__auto_resume: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Одноразовое продолжение отменено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["CancelResumeOutcome"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__blocks__block_id_: {
        parameters: {
            query?: {
                offset?: number;
                limit?: number;
            };
            header?: never;
            path: {
                id: string;
                block_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Текст блока; смещения в байтах UTF-8 */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BlockPage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__bookmarks: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Все закладки разговора в порядке ленты, до 500 */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BookmarkView"][];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__bookmarks__kind___target_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
                /** @description input или block */
                kind: string;
                /** @description Ввод или верхний блок ленты */
                target_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Такая закладка уже есть */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BookmarkView"];
                };
            };
            /** @description Закладка создана */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BookmarkView"];
                };
            };
            /** @description Разговор или цель не найдены */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Неизвестный вид цели */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__bookmarks__kind___target_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
                /** @description input или block */
                kind: string;
                /** @description Ввод или верхний блок ленты */
                target_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Закладка удалена; повтор безвреден */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Неизвестный вид цели */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__branch: {
        parameters: {
            query: {
                /** @description Сообщение владельца, с которого начнётся ветка. */
                at: string;
                /** @description Пересчитать путь для этого агента; по умолчанию агент источника. */
                harness?: string;
                /** @description Пересчитать путь для этой модели; по умолчанию модель источника. */
                model?: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Что получит ветка с этого сообщения */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BranchPreview"];
                };
            };
            /** @description Нет сессии или сообщения в ней */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description branch_side_chat, branch_not_owner_input, branch_input_not_delivered, branch_input_rewound */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__compact: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сжатие контекста запрошено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["CompactOutcome"];
                };
            };
            /** @description Конфликт состояния, причина в details.reason */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__crunch: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CrunchSetting"];
            };
        };
        responses: {
            /** @description Кранч изменён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__delegation: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Вызовы субагентов */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["DelegationNode"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__draft: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Черновик поля ввода; пустой текст значит, что черновика нет */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["DraftView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__draft: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PutDraft"];
            };
        };
        responses: {
            /** @description Черновик сохранён; пустой текст удаляет его */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["DraftView"];
                };
            };
            /** @description Текст длиннее 64 КиБ или вложение не готово/чужое */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description draft_revision_conflict: актуальный черновик в details.draft */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__executions: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Исполнение создано */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["StartedExecution"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__goal: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoalBody"];
            };
        };
        responses: {
            /** @description Команда управления целью принята */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GoalOutcome"];
                };
            };
            /** @description Конфликт состояния или отсутствует возможность, причина в details.reason */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__groups: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GroupsBody"];
            };
        };
        responses: {
            /** @description Группы изменены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__groups__group_id__pin: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                group_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия закреплена в группе */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description not_found или group_not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__groups__group_id__pin: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                group_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия откреплена в группе */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description not_found или group_not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__history: {
        parameters: {
            query?: {
                before?: string;
                after?: string;
                /** @description Место в ленте: окно вокруг него вместо страницы от края. */
                around?: string;
                limit?: number;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Окно истории в порядке scope_seq */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["HistoryPage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__hung_episodes__episode_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                episode_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Состояние карточки «Ход завис»: open или причина закрытия */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EpisodeView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__hung_episodes__episode_id__interrupt: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                episode_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Зависший ход прерван */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["StopOutcome"];
                };
            };
            /** @description Карточка закрыта, причина hung_episode_resolved */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__hung_episodes__episode_id__steer: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                episode_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Ожидающий ввод влит в зависший ход */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SendNowOutcome"];
                };
            };
            /** @description Карточка закрыта, причина hung_episode_resolved */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__images: {
        parameters: {
            query?: {
                before?: string;
                after?: string;
                /** @description Место картинки в виде `<kind>:<uuid>`: окно вокруг неё вместо страницы от края. */
                around?: string;
                limit?: number;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Все картинки разговора в порядке ленты: вложения, картинки блоков и файлы */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ImagesPage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__inline_suggestion: {
        parameters: {
            query: {
                block_id: string;
                /** @description Ревизия блока, которую видел клиент; устаревшая даёт пустую проекцию. */
                revision: number;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Проверенная терминальная подсказка закрытого ответа и, только для текущего хода, живая привязка к пустому полю */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["InlineSuggestionView"];
                };
            };
            /** @description Разговор или блок не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__inline_suggestion: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["InsertSuggestion"];
            };
        };
        responses: {
            /** @description Подсказка стала обычным черновиком: ревизия и та же привязка, текста в ответе нет */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["InlineSuggestionInserted"];
                };
            };
            /** @description Негодная форма или привязка */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Разговор или блок не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Предложение устарело, поле занято или согласие изменилось */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__inputs: {
        parameters: {
            query?: {
                before?: string;
                limit?: number;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сообщения владельца в порядке ленты */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OwnerInputsPage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__inputs: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SubmitBody"];
            };
        };
        responses: {
            /** @description Сообщение в очереди */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SubmittedInput"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_conversations__id__inputs__input_id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                input_id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EditInputBody"];
            };
        };
        responses: {
            /** @description Ожидающий ввод исправлен */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EditInputOutcome"];
                };
            };
            /** @description Конфликт состояния, причина в details.reason */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__inputs__input_id__send_now: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                input_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Ожидающий ввод влит в идущий ход */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SendNowOutcome"];
                };
            };
            /** @description Конфликт состояния, причина в details.reason; codex_sandbox_unavailable — переключение в read_only нечем применить */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__instructions: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Файлы инструкций проекта */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectListView"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__instructions__file_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                file_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Содержимое файла инструкций проекта */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectFileView"];
                };
            };
            /** @description Файл изменился на машине, воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__instructions__file_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                file_id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProjectWriteBody"];
            };
        };
        responses: {
            /** @description Файл инструкций проекта записан */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectWriteView"];
                };
            };
            /** @description Файл изменился на машине, воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__interrupt: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Остановка запрошена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["StopOutcome"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__lanes__block_id_: {
        parameters: {
            query?: {
                before?: string;
                limit?: number;
            };
            header?: never;
            path: {
                id: string;
                block_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Страница ленты субагента: корень и потомки от нового к старому */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LanePage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__notifications: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NotificationsMuteBody"];
            };
        };
        responses: {
            /** @description Режим уведомлений изменён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__nudge: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Правило автопинка и последние события */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NudgeState"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__nudge: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OwnerUpdate"];
            };
        };
        responses: {
            /** @description Правило сохранено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NudgeRuleView"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Некорректные значения */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__nudge: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Правило снято */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__nudge_events: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Последние события автопинка */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NudgeEvents"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__queue_continue: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Очередь продолжена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ContinueOutcome"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__read: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ReadBody"];
            };
        };
        responses: {
            /** @description Прочитанность сохранена */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__requests__request_id__decision: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
                /** @description 1 */
                "X-Canterlot-Client": string;
            };
            path: {
                id: string;
                request_id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["DecisionBody"];
            };
        };
        responses: {
            /** @description Решение сохранено; повтор возвращает первый ответ */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["DecisionOutcomeView"];
                };
            };
            /** @description Некорректный запрос */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Запрос или сессия не найдены */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description decision_conflict, request_not_open или idempotency_conflict */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description decision_invalid: ответ не подходит к контракту */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__resolve_owner_lost: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Решение по потерянному исполнению передано машине */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ResolveOwnerLostOutcome"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__restore: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия возвращена из корзины */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description not_found или conversation_deleted */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__resume: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ResumeBody"];
            };
        };
        responses: {
            /** @description Исполнение возобновлено */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["StartedExecution"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__rewind: {
        parameters: {
            query: {
                /** @description Сообщение владельца, на котором нажали «Откатить сюда». */
                at: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Что даст откат на этом сообщении; почему нельзя — в unavailable_reason */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RewindPreview"];
                };
            };
            /** @description Нет сессии или сообщения в ней */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__rewinds: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CreateRewind"];
            };
        };
        responses: {
            /** @description Разговор откатан; повтор с тем же ключом отдаёт тот же откат */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RewindDetail"];
                };
            };
            /** @description Нет сессии или сообщения в ней */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description side_chat, not_owner_input, not_delivered, input_rewound, steer_into_foreign_turn, turn_running, queue_not_empty, unconfirmed_delivery, compaction_open, command_in_flight, rewind_unresolved, secret_request_open, background_work, not_startable, rewind_stale */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__rewinds__rewind_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                rewind_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Откат с историей, которую получает агент, и текстом для поля ввода */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RewindDetail"];
                };
            };
            /** @description Нет сессии или отката в ней */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__rewinds__rewind_id__undo: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
                rewind_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Откат отменён; повтор тоже 200 */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RewindDetail"];
                };
            };
            /** @description Нет сессии или отката в ней */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description rewind_dispatched */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__routine_reports__report_id__dismiss: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                report_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Карточка закрыта; повтор безвреден */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description not_found: нет такого разговора или карточки */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__runs__run_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                run_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сведения о ходе */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RunInfo"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__scheduled: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Отложенные сообщения */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduledMessage"][];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__scheduled: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ScheduleBody"];
            };
        };
        responses: {
            /** @description Сообщение запланировано */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduledMessage"];
                };
            };
            /** @description Конфликт или слишком много сообщений */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Время вне допустимого диапазона */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__secret_requests: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Все запросы разговора, новые первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SecretRequestList"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__session_catalog: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Имена навыков проекта живого чата только для просмотра: статус ready, busy или unavailable */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SessionCatalogView"];
                };
            };
            /** @description Разговора нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_conversations__id__settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SettingsPatch"];
            };
        };
        responses: {
            /** @description Настройки изменены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SettingsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__side: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Боковой чат уже есть */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SideView"];
                };
            };
            /** @description Боковой чат создан */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SideView"];
                };
            };
            /** @description unsupported_harness, capability_missing, side_of_side, side_not_started, side_parent_busy */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__side: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Боковой чат остановлен и удалён; повтор безвреден */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__snapshot: {
        parameters: {
            query?: {
                history_limit?: number;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Снимок разговора и граница журнала */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Snapshot_ConversationSnapshot"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_conversations__id__snooze: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SnoozeBody"];
            };
        };
        responses: {
            /** @description Сессия отложена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ConversationDetail"];
                };
            };
            /** @description Срок вне допустимого диапазона */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__snooze: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия возвращена */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__spawn_queue: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Разговор */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Очередь запусков разговора */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SpawnQueueView"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__spawn_queue__queue_id_: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Разговор */
                id: string;
                /** @description Элемент очереди */
                queue_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Элемент отменён или уже завершён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SpawnQueueActionView"];
                };
            };
            /** @description Элемент не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__spawn_queue__queue_id__start_now: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Разговор */
                id: string;
                /** @description Элемент очереди */
                queue_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия запущена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SpawnQueueActionView"];
                };
            };
            /** @description Элемент не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Элемент уже завершён или запуск отклонён: `details.reason` = `spawn_refused`, разбор в `details.spawn_refusal` */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__spend_reserve: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Текущее предложение потратить резерв */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ReserveHoldView"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__spend_reserve: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ReserveHoldProof"];
            };
        };
        responses: {
            /** @description Решение о продолжении за счёт резерва */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SpendOutcome"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Доказательство устарело или конфликт ключа */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__spend_reserve_prepare: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Эпизод резерва подготовлен без выдачи разрешения */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ReserveHoldView"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Резерв уже не ждёт подтверждения */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_conversations__id__stop: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["StopBody"];
            };
        };
        responses: {
            /** @description Остановка исполнения запрошена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["StopExecutionOutcome"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_conversations__id__trash: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сессия удалена окончательно */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description not_found или conversation_deleted */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description invalid_state: сессия не в корзине */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_conversations__id__usage: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Токены за сессию и её делегатов */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SessionUsageView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_dictation: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description WSS диктовки: start, звук, finish/cancel; ответ state/text/final/error, см. docs/design/dictation.md §9 */
            101: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_dictation_status: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Служба речи доступна или причина отказа */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["DictationStatus"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_dictation_terms: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Словарь замен в порядке владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["TermsBody"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_dictation_terms: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["TermsBody"];
            };
        };
        responses: {
            /** @description Список заменён целиком */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["TermsBody"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_dictation_warm: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Прогрев запущен или уже идёт; недоступная служба тоже даёт 204 */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Нет сеанса владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_events: {
        parameters: {
            query: {
                scope: string;
                /** @description Курсор журнала. Без него ответ — только голова: `events` пуст. */
                after?: string;
                limit?: number;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Диапазон событий либо требование нового снимка */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RangeResponse"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_go_accounts: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Источники, права и готовность именованных пар OpenCode Go */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GoAccountsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_go_accounts_conversion_confirm: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoConversionConfirmBody"];
            };
        };
        responses: {
            /** @description Пара зарегистрирована или переведена, возвращён обновлённый обзор */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GoAccountsView"];
                };
            };
            /** @description Предпросмотр устарел или есть препятствие */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Негодное подтверждение */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_go_accounts_conversion_preview: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoConversionPreviewBody"];
            };
        };
        responses: {
            /** @description Предпросмотр перевода или новой пары без изменений */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GoConversionPreviewView"];
                };
            };
            /** @description Состояние изменилось */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Негодная цель */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_go_accounts_legacy_polling: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoLegacyDecision"];
            };
        };
        responses: {
            /** @description Решение принято. Перечитайте обзор */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Состояние изменилось или проверка невозможна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Некорректное решение */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_go_accounts_native_pair: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoNativePairDecision"];
            };
        };
        responses: {
            /** @description Решение владельца записано. Текущее состояние возвращает обзор */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Пара или решение изменились либо нативный запуск закрыт */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Некорректная ревизия */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_go_accounts__account__permissions: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                account: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoAccountPermissionsBody"];
            };
        };
        responses: {
            /** @description Постоянные права пары сохранены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GoAccountPermissionsView"];
                };
            };
            /** @description Ревизия прав устарела */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Негодный запрос прав */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_go_selection_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GoTurnCostBody"];
            };
        };
        responses: {
            /** @description Стоимость хода Авто сохранена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GoTurnCostView"];
                };
            };
            /** @description Ревизия настройки устарела */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Негодная стоимость хода */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_groups: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Группы */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Group"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_groups: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GroupBody"];
            };
        };
        responses: {
            /** @description Группа создана */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Group"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_groups__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Группа удалена */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_groups__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["GroupPatch"];
            };
        };
        responses: {
            /** @description Группа изменена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Group"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_hibernate_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Настройка усыпления простаивающих сессий */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["HibernateSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_hibernate_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["HibernateSettings"];
            };
        };
        responses: {
            /** @description Настройка сохранена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["HibernateSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_hub_release: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Последний выпуск canterlot, отметка проверки, число идущих сессий и состояние обновлялки */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["UpdatesView"];
                };
            };
            /** @description Требуется вход владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_hub_release_apply: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ApplyBody"];
            };
        };
        responses: {
            /** @description Обновление запущено; в ответе номер хода */
            202: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApplyView"];
                };
            };
            /** @description Некорректный запрос или нет ключа идемпотентности */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Требуется сеанс владельца: токен машины не подходит */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Выпуск не последний, обновлялка занята или отказала */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_hub_release_check: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Проверка прошла (удачная или нет); ответ — тот же вид, что у GET */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["UpdatesView"];
                };
            };
            /** @description Требуется вход владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Проверку просили меньше минуты назад или ещё не вышел Retry-After */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_hub_release_requests__request_id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Идентификатор заявки или подтверждённый номер хода */
                request_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Адресное состояние заявки: ревизия, текущая и последняя операции, серверная оценка ожидания */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ApplyStateView"];
                };
            };
            /** @description Требуется вход владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Заявка не найдена */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_inputs__id__cancel: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Отмена запрошена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["CancelOutcome"];
                };
            };
            /** @description Конфликт состояния, причина в details.reason */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_jobs: {
        parameters: {
            query?: {
                /** @description Машина (id). */
                machine?: string;
                /**
                 * @description Состояние: `queued`, `dispatched`, `waiting_lease`, `running`, `succeeded`, `failed`,
                 *     `timed_out`, `canceled` или `lost`.
                 */
                state?: string;
                /** @description Разговор-заказчик. */
                conversation?: string;
                /** @description Не больше 200, по умолчанию 50; новые первыми. */
                limit?: number;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Задачи на месте, новые первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JobList"];
                };
            };
            /** @description Неизвестное состояние или предел */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_jobs__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Задача */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Задача и хвост вывода */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JobDetail"];
                };
            };
            /** @description Задачи нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_jobs__id__cancel: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Задача */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Отмена принята: очередь закрыта сразу, идущую задачу воркер подтвердит; потерянной команда уйдёт, когда машина вернётся */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JobView"];
                };
            };
            /** @description Задачи нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_jobs__id__log: {
        parameters: {
            query?: {
                /** @description Позиция в выводе; без неё — последние `limit` байт хвоста. */
                offset?: number;
                /** @description Не больше 65536, по умолчанию 16384. */
                limit?: number;
            };
            header?: never;
            path: {
                /** @description Задача */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Кусок журнала: хвост хаба, пока задача идёт, и полный журнал после конца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LogSlice"];
                };
            };
            /** @description Задачи нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_limit_display: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Настройки показа лимитов */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitDisplay"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_limit_display: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["LimitDisplayUpdate"];
            };
        };
        responses: {
            /** @description Настройки показа сохранены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitDisplay"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_limit_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Пороги лимитов владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitSettingsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_limit_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["LimitSettingsBody"];
            };
        };
        responses: {
            /** @description Пороги сохранены */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitSettingsView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_limit_sources: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Источники лимитов и ручные привязки владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitSourcesView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_limit_sources: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["LimitSourcesPutBody"];
            };
        };
        responses: {
            /** @description Привязка сохранена и ожидающие ходы пересчитаны */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitSourcesView"];
                };
            };
            /** @description Ревизия или предпросмотр устарели */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Негодная привязка */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_limit_sources_preview: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["LimitSourcesPreviewBody"];
            };
        };
        responses: {
            /** @description Предпросмотр привязки без изменений */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LimitSourcesPreviewView"];
                };
            };
            /** @description Ревизия изменилась */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Негодная привязка */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_limits: {
        parameters: {
            query?: {
                /** @description Только этот провайдер. */
                provider?: string;
                /** @description Только эта учётная запись провайдера. */
                account?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Текущие лимиты провайдеров, чьи харнессы есть в каталоге машин владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProviderView"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_limits_history: {
        parameters: {
            query?: {
                provider?: string;
                /** @description Только эта учётная запись провайдера; без параметра — все. */
                account?: string;
                from?: string;
                to?: string;
                tz?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Расход и история лимитов */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["History"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_limits_refresh: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Просьба об опросе отправлена воркерам; новые показания придут событием limits_changed */
            202: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RefreshView"];
                };
            };
            /** @description Нет доступного воркера с лимитами */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Опрос просили слишком недавно */
            429: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Машины владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineView"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_machines_join_codes: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["JoinCodeBody"];
            };
        };
        responses: {
            /** @description Машина заведена, код выдан */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JoinCodeView"];
                };
            };
            /** @description invalid_request: пустое или слишком длинное имя */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description ca_unavailable или enroll_endpoint_missing */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines_pending: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Ожидающие машины, старые первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PendingMachinesView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Машина */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__archive: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["MachineArchiveBody"];
            };
        };
        responses: {
            /** @description Видимость машины в основном списке */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineManagement"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Машина ожидает подключения, карточка изменилась или ключ занят */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__claude_histories: {
        parameters: {
            query: {
                workdir: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Беседы Claude Code рабочего каталога, свежие первыми; пусто, если машина не ответила */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ClaudeHistoryList"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__diagnostics: {
        parameters: {
            query?: {
                /** @description Размер страницы хронологии: 1–50, по умолчанию 20. */
                limit?: number;
                /** @description Непрозрачное продолжение `next_cursor` предыдущей страницы. */
                cursor?: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Безопасная диагностика машины и применимость конфигурации */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineDiagnosticsView"];
                };
            };
            /** @description Неверный размер страницы или продолжение */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__harnesses_opencode_login: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Состояние входа OpenCode и число сессий, которые можно продолжить */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LoginView"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_machines__id__harnesses_opencode_login: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Попытка начата или возвращена идущая */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LoginView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description machine_unavailable или capability_missing */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_machines__id__harnesses_opencode_login: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Попытка отменена или отменять нечего */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LoginView"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_machines__id__harnesses_opencode_login: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["LoginResumeBody"];
            };
        };
        responses: {
            /** @description Переключатель продолжения изменён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["LoginView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_machines__id__join_code: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Новый код той же машины */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JoinCodeView"];
                };
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description machine_not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description machine_not_pending, ca_unavailable или enroll_endpoint_missing */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__mcp_servers: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Настроенные MCP-серверы по CLI и выбор «Давать делегатам» */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineMcpServersView"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_machines__id__mcp_servers: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["McpConfigBody"];
            };
        };
        responses: {
            /** @description Сервер добавлен в выбранные CLI */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["McpConfigResponse"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__mcp_servers_delegation: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["McpDelegationBody"];
            };
        };
        responses: {
            /** @description Выбор «Давать делегатам» сохранён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineMcpServersView"];
                };
            };
            /** @description Воркер без возможности, машина недоступна или имя не из списка */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__mcp_servers__name_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                name: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["McpConfigBody"];
            };
        };
        responses: {
            /** @description Сервер изменён в выбранных CLI */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["McpConfigResponse"];
                };
            };
            /** @description Конфиг изменился, воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_machines__id__mcp_servers__name_: {
        parameters: {
            query: {
                harnesses: string;
            };
            header?: never;
            path: {
                id: string;
                name: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сервер удалён из выбранных CLI */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["McpConfigResponse"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__mcp_servers__name__enabled: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
                name: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["McpEnabledBody"];
            };
        };
        responses: {
            /** @description Выключатель сервера сохранён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["McpConfigResponse"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__opencode_catalog: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Настройка моделей OpenCode и то, что о них знает воркер */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OpenCodeCatalogView"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__opencode_catalog: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OpenCodeSetting"];
            };
        };
        responses: {
            /** @description Настройка сохранена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OpenCodeCatalogView"];
                };
            };
            /** @description Негодное поле */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Воркер без возможности */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_machines__id__opencode_catalog: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Настройка снята: действуют значения worker.toml */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OpenCodeCatalogView"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_machines__id__opencode_catalog_preview: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OpenCodePreviewBody"];
            };
        };
        responses: {
            /** @description Каталог, который дала бы такая настройка */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OpenCodePreviewView"];
                };
            };
            /** @description Негодное поле */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__owner_instructions: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Метаданные инструкций владельца и проекты памяти */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OwnerOverviewView"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__owner_instructions_file: {
        parameters: {
            query: {
                kind: string;
                project?: string;
                name?: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Содержимое одного файла инструкций владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OwnerFileContent"];
                };
            };
            /** @description Воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__owner_instructions_file: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OwnerWriteBody"];
            };
        };
        responses: {
            /** @description Файл инструкций владельца записан */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OwnerWriteView"];
                };
            };
            /** @description Файл изменился на машине, воркер без возможности или машина недоступна */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_machines__id__pending: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Ожидающая машина отозвана */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description reauth_required */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description machine_not_found */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description machine_not_pending */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_machines__id__remote_work: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RemoteWorkBody"];
            };
        };
        responses: {
            /** @description Выключатель удалённой работы сохранён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RemoteWorkBody"];
                };
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_machines__id__revoke: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["MachineRevokeBody"];
            };
        };
        responses: {
            /** @description Доступ отозван, видимость не меняется */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MachineManagement"];
                };
            };
            /** @description Нет подтверждения отключения этой машины */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Нужен недавний вход владельца */
            403: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Машины нет у владельца */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Машина защищена или занята, карточка изменилась или ключ занят */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__workdirs_recent: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Последние каталоги для экрана новой сессии */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Workdirs"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_machines__id__workdirs_suggest: {
        parameters: {
            query: {
                path: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Существующие каталоги машины по введённому пути; пустой список, если машина не ответила */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Workdirs"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_maintenance: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Владельческая проекция обслуживания: затронутые машины и свои задачи в очереди */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MaintenanceStatusView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_me: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Владелец */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MeView"];
                };
            };
            /** @description Нет сеанса */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_media__id_: {
        parameters: {
            query?: never;
            header?: {
                /** @description Один байтовый диапазон: bytes=a-b, bytes=a- или bytes=-n; несколько диапазонов и неверная запись игнорируются */
                Range?: string | null;
                /** @description Сильный ETag: при другом ETag диапазон игнорируется и отдаётся весь файл */
                "If-Range"?: string | null;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Картинка, на которую смотрел агент: тип из проверенного списка, показ на месте, ETag равен SHA-256 */
            200: {
                headers: {
                    /** @description Всегда bytes */
                    "Accept-Ranges"?: string;
                    /** @description SHA-256 содержимого в кавычках */
                    ETag?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "image/png": components["schemas"]["BinaryContent"];
                    "image/jpeg": components["schemas"]["BinaryContent"];
                    "image/webp": components["schemas"]["BinaryContent"];
                    "image/gif": components["schemas"]["BinaryContent"];
                };
            };
            /** @description Запрошенный диапазон; те же заголовки, что у полного ответа */
            206: {
                headers: {
                    /** @description bytes первый-последний/размер */
                    "Content-Range"?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "image/png": components["schemas"]["BinaryContent"];
                    "image/jpeg": components["schemas"]["BinaryContent"];
                    "image/webp": components["schemas"]["BinaryContent"];
                    "image/gif": components["schemas"]["BinaryContent"];
                };
            };
            /** @description Содержимое не изменилось: отдаётся при совпадении If-None-Match */
            304: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Диапазон целиком за пределами файла */
            416: {
                headers: {
                    /** @description bytes *\/размер */
                    "Content-Range"?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_media__id__preview: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Уменьшенный показ картинки: JPEG не больше 1024 по длинной стороне; анимация и слишком крупные файлы отдаются как есть */
            200: {
                headers: {
                    /** @description SHA-256 оригинала плюс версия показа */
                    ETag?: string;
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "image/jpeg": components["schemas"]["BinaryContent"];
                    "image/gif": components["schemas"]["BinaryContent"];
                    "image/webp": components["schemas"]["BinaryContent"];
                    "image/png": components["schemas"]["BinaryContent"];
                };
            };
            /** @description Показ не изменился: отдаётся при совпадении If-None-Match */
            304: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_memory: {
        parameters: {
            query?: {
                /** @description Обязателен: `work` или `personal`. */
                domain?: string;
                /** @description Только записи этого проекта (канонический каталог). */
                project?: string;
                kind?: string;
                /** @description Поиск по теме и тексту. */
                q?: string;
                /** @description `active` (по умолчанию) или `archived`. */
                status?: string;
                /** @description Только активные записи старше 30 дней, которые агенты не читали последние 30 дней. */
                unread?: boolean;
                cursor?: string;
                /** @description До 100, по умолчанию 50. */
                limit?: number;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Записи одного домена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryListPage"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_memory: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CreateMemoryBody"];
            };
        };
        responses: {
            /** @description Запись создана */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryEntryView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_memory_usage: {
        parameters: {
            query?: {
                /** @description Обязателен: `work` или `personal`. */
                domain?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Журнал использования памяти домена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryUsageView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_memory__id_: {
        parameters: {
            query?: {
                /** @description Обязателен: `work` или `personal`. */
                domain?: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Запись */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryEntryView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_memory__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["UpdateMemoryBody"];
            };
        };
        responses: {
            /** @description Запись изменена; версия выросла */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryEntryView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_memory__id_: {
        parameters: {
            query?: {
                /** @description Обязателен: `work` или `personal`. */
                domain?: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Запись и её прошлые версии удалены навсегда */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_memory__id__archive: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ArchiveMemoryBody"];
            };
        };
        responses: {
            /** @description Запись в архиве */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryEntryView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_memory__id__restore: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RestoreMemoryBody"];
            };
        };
        responses: {
            /** @description Запись снова активна */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryEntryView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_memory__id__revisions: {
        parameters: {
            query?: {
                /** @description Обязателен: `work` или `personal`. */
                domain?: string;
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Прошлые версии записи, новые первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MemoryRevisionView"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_message_snippets: {
        parameters: {
            query?: {
                /** @description `global` или `project`. */
                scope?: string;
                /** @description Канонический workdir сессии; непустой только для `project`. */
                project_key?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Заготовки владельца в области */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MessageSnippet"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_message_snippets: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CreateSnippetBody"];
            };
        };
        responses: {
            /** @description Заготовка создана */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MessageSnippet"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_message_snippets_order: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ReorderSnippets"];
            };
        };
        responses: {
            /** @description Порядок сохранён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MessageSnippet"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_message_snippets__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Заготовка */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MessageSnippet"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_message_snippets__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Заготовка удалена */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_message_snippets__id_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["UpdateSnippetBody"];
            };
        };
        responses: {
            /** @description Заготовка изменена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["MessageSnippet"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_model_benchmarks: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Состояние справочных данных Artificial Analysis */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BenchmarkStatusView"];
                };
            };
            /** @description Требуется вход владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_model_benchmarks_refresh: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Обновление выполнено или не удалось: код ошибки в last_error */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["BenchmarkStatusView"];
                };
            };
            /** @description Требуется вход владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Обновление запрещено: ключ, недавняя попытка или мало квоты */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_model_usage: {
        parameters: {
            query?: {
                /** @description Начало диапазона включительно, RFC 3339, граница минуты в UTC; только вместе с `to`. */
                from?: string;
                /** @description Конец диапазона исключительно, RFC 3339, граница минуты в UTC; только вместе с `from`. */
                to?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Расход токенов владельца по моделям за период; без параметров — за всё время */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ModelUsageReport"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_openapi_json: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Документ OpenAPI */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": unknown;
                };
            };
            /** @description Нет сеанса */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_plan: {
        parameters: {
            query: {
                /** @description Разговор оркестратора. */
                orchestrator: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Доска плана оркестратора с коммитами и отчётом исполнителей */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PlanList"];
                };
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_presence: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PresenceBody"];
            };
        };
        responses: {
            /** @description Отметка учтена */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Разговор не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_presets: {
        parameters: {
            query?: {
                purpose?: components["schemas"]["PresetPurpose"];
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Пресеты владельца без текста */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PresetSummary"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_presets: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PresetBody"];
            };
        };
        responses: {
            /** @description Пресет создан */
            201: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Preset"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_presets__id_: {
        parameters: {
            query?: {
                purpose?: components["schemas"]["PresetPurpose"];
            };
            header?: never;
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Пресет; текст только у пользовательского */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Preset"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_presets__id_: {
        parameters: {
            query?: {
                purpose?: components["schemas"]["PresetPurpose"];
            };
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Пресет удалён, сессии держат копию */
            204: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_presets__id_: {
        parameters: {
            query?: {
                purpose?: components["schemas"]["PresetPurpose"];
            };
            header: {
                "Idempotency-Key": string;
            };
            path: {
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PresetPatchBody"];
            };
        };
        responses: {
            /** @description Пресет изменён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Preset"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_prompt_suggestion_settings: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Подсказки следующего сообщения владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PromptSuggestionSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_prompt_suggestion_settings: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PromptSuggestionSettings"];
            };
        };
        responses: {
            /** @description Настройка сохранена; выключение стирает показанные подсказки */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PromptSuggestionSettings"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_provider_billing: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Дни оплаты подписок и ближайшие даты */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProviderBillingView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_provider_billing: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProviderBillingBody"];
            };
        };
        responses: {
            /** @description День оплаты сохранён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProviderBillingView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_routing_policy: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Политика маршрутизации владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RoutingPolicyView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_routing_policy: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RoutingPolicyBody"];
            };
        };
        responses: {
            /** @description Политика сохранена */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RoutingPolicyView"];
                };
            };
            /** @description Устаревшая ревизия */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_routing_policy_preview: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RoutingPreviewBody"];
            };
        };
        responses: {
            /** @description Выбор маршрута и запас машины */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RoutingPreviewView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_scheduled__id_: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Отложенное сообщение */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Сообщение отменено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduledMessage"];
                };
            };
            /** @description Сообщение уже обработано */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_scheduled__id_: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Отложенное сообщение */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PatchScheduled"];
            };
        };
        responses: {
            /** @description Сообщение изменено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduledMessage"];
                };
            };
            /** @description Сообщение уже обработано */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_schedules: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Расписания владельца */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"][];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_schedules: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NewSchedule"];
            };
        };
        responses: {
            /** @description Расписание создано */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"];
                };
            };
            /** @description Конфликт ключа */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Некорректное расписание */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_schedules_defaults: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Пояс владельца по умолчанию для нового расписания */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduleDefaults"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_schedules_native_auto_preview: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ScheduleAutoPreviewBody"];
            };
        };
        responses: {
            /** @description Сохранённые профили и новый выбор без запуска */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduleAutoPreview"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Устаревшая ревизия */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Недоступная цель или выбор */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_schedules_preview: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PreviewBody"];
            };
        };
        responses: {
            /** @description Следующие моменты в UTC */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": string[];
                };
            };
            /** @description Некорректное выражение */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_schedules__id_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Расписание */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    delete__api_v1_schedules__id_: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RevisionBody"];
            };
        };
        responses: {
            /** @description Расписание удалено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    patch__api_v1_schedules__id_: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PatchSchedule"];
            };
        };
        responses: {
            /** @description Расписание изменено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Устаревшая ревизия */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Некорректное расписание */
            422: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_schedules__id__pause: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RevisionBody"];
            };
        };
        responses: {
            /** @description Расписание на паузе */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_schedules__id__resume: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RevisionBody"];
            };
        };
        responses: {
            /** @description Расписание возобновлено */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Schedule"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_schedules__id__run: {
        parameters: {
            query?: never;
            header: {
                /** @description Ключ операции */
                "Idempotency-Key": string;
            };
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RunBody"];
            };
        };
        responses: {
            /** @description Запуск принят */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduleRun"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_schedules__id__runs: {
        parameters: {
            query?: {
                /** @description `next_cursor` предыдущей страницы; момент последнего запуска. */
                cursor?: string;
                limit?: number;
            };
            header?: never;
            path: {
                /** @description Расписание */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description История запусков */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ScheduleRunPage"];
                };
            };
            /** @description Расписание не найдено */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_search: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SearchBody"];
            };
        };
        responses: {
            /** @description Совпадения, новые первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SearchPage"];
                };
            };
            /** @description Пустой или длинный запрос, неверный курсор, размер страницы или период */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Поиск не уложился в срок */
            503: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_secret_requests__id__answer: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Запрос секрета */
                id: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["AnswerBody"];
            };
        };
        responses: {
            /** @description Ответ принят; для значения — доставка началась */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SecretRequestView"];
                };
            };
            /** @description Запрос не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Машина не на связи, сессия не работает (session_not_running), запрос закрыт или превышен предел */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Значение больше 16 КиБ */
            413: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    post__api_v1_secret_requests__id__revoke: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                /** @description Запрос секрета */
                id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Файл будет удалён воркером */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SecretRequestView"];
                };
            };
            /** @description Запрос не найден */
            404: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Значение ещё не доставлено */
            409: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_snapshot_conversations: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Снимок списка и граница журнала */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Snapshot_ListSnapshot"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_snapshot_machines: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Снимок машин и граница журнала */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Snapshot_MachinesSnapshot"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_spawn_whitelist: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Белый список делегирования */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["WhitelistView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_spawn_whitelist: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["WhitelistBody"];
            };
        };
        responses: {
            /** @description Список сохранён */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["WhitelistView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_subscriptions: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Подписки с квотой в порядке реестра */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SubscriptionList"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_suggestion_consent__harness_: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                harness: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Согласие владельца на подсказки для харнесса; строки нет — выключено с ревизией 0 */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SuggestionConsentView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    put__api_v1_suggestion_consent__harness_: {
        parameters: {
            query?: never;
            header: {
                "Idempotency-Key": string;
            };
            path: {
                harness: string;
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SuggestionConsentBody"];
            };
        };
        responses: {
            /** @description Согласие сохранено; запрос к модели этим не разрешается */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SuggestionConsentView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_updates: {
        parameters: {
            query?: {
                /** @description 1–100, по умолчанию 50. */
                limit?: number;
                /** @description `next_cursor` предыдущей страницы. */
                cursor?: string;
                /** @description Имя машины; необязательно. */
                machine?: string;
                /** @description Вид события; необязательно. */
                kind?: string;
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Лента обновлений CLI и моделей, свежие первыми */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["UpdatePage"];
                };
            };
            /** @description Неверный курсор, фильтр или размер страницы */
            400: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Требуется вход владельца */
            401: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__api_v1_ws: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description WSS canterlot.v1; кадры ClientOp / ServerOp в events.schema.json */
            101: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content?: never;
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__healthz: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Процесс жив */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProbeView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
    get__readyz: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Хаб готов */
            200: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProbeView"];
                };
            };
            /** @description База или фоновая служба недоступна, либо установка не совпадает */
            503: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProbeView"];
                };
            };
            /** @description Ошибка в формате ErrorEnvelope; код из ErrorCode, повтор определяет retry */
            default: {
                headers: {
                    /** @description Часы хаба: целые миллисекунды Unix */
                    "X-Server-Time-Ms"?: number;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ErrorEnvelope"];
                };
            };
        };
    };
}
