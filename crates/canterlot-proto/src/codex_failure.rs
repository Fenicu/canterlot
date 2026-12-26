//! Единый словарь итогов Codex для воркера и хаба. В журнал попадают
//! только константы из таблицы и проверенный HTTP-статус.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Diagnosis {
    pub code: &'static str,
    pub status: Option<u16>,
    pub category: &'static str,
    reason: &'static str,
}

impl Diagnosis {
    pub fn new(code: &str, status: Option<u16>) -> Option<Self> {
        if status.is_some_and(|s| !(100..=599).contains(&s)) {
            return None;
        }
        let (code, reason, base) = REASONS.iter().copied().find(|row| row.0 == code)?;
        // Статус уточняет только сетевые и серверные отказы. Именованный
        // запрет, лимит или неверный запрос не превращаются в сбой сервера.
        let category = match (base, status) {
            ("transport_error" | "server_error" | "overloaded" | "attempts", Some(s)) => match s {
                401 | 403 => "authentication_failed",
                402 => "billing_error",
                429 => "rate_limit",
                400..=499 => "invalid_request",
                529 => "overloaded",
                500..=599 if base == "overloaded" => "overloaded",
                500..=599 => "server_error",
                _ => "unknown",
            },
            ("attempts", None) => "unknown",
            ("unknown", Some(_)) if code == "other" => return None,
            _ => base,
        };
        Some(Self {
            code,
            status,
            category,
            reason,
        })
    }

    pub fn summary(self) -> String {
        let mut result = format!("codex:v1:{}", self.code);
        if let Some(status) = self.status {
            result.push_str(&format!(":{status}"));
        }
        result
    }

    pub fn parse(summary: &str) -> Option<Self> {
        let raw = summary.strip_prefix("codex:v1:")?;
        let (code, status) = match raw.split_once(':') {
            Some((code, s)) if s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()) => {
                (code, Some(s.parse().ok()?))
            }
            Some(_) => return None,
            None => (raw, None),
        };
        Self::new(code, status)
    }

    pub fn text(self) -> String {
        match self.status {
            Some(s) => format!("{} (HTTP {s})", self.reason),
            None => self.reason.into(),
        }
    }
}

#[rustfmt::skip]
const REASONS:&[(&str,&str,&str)]=&[
    ("other","Ошибка Codex, причина недоступна","unknown"),
    ("responseStreamConnectionFailed","Не удалось подключиться к потоку ответа Codex","transport_error"),
    ("responseStreamDisconnected","Соединение прервалось во время ответа Codex","transport_error"),
    ("httpConnectionFailed","Не удалось установить HTTP-соединение с Codex","transport_error"),
    ("responseTooManyFailedAttempts","Codex исчерпал попытки получить ответ","attempts"),
    ("serverOverloaded","Сервер перегружен","overloaded"),
    ("internalServerError","Внутренняя ошибка сервера Codex","server_error"),
    ("modelNotFound","Модель не найдена в Codex","model_not_found"),
    ("badRequest","Некорректный запрос к Codex","invalid_request"),
    ("unauthorized","Codex требует входа: выполните codex login на машине","authentication_failed"),
    ("contextWindowExceeded","Заполнено окно контекста Codex","max_output_tokens"),
    ("usageLimitExceeded","Исчерпан лимит Codex","rate_limit"),
    ("rateLimitExceeded","Codex ограничил частоту запросов","rate_limit"),
    ("sessionBudgetExceeded","Исчерпан бюджет сессии Codex","billing_error"),
    ("apiKeySpendLimitExceeded","Исчерпан бюджет ключа API Codex","billing_error"),
    ("projectSpendLimitExceeded","Исчерпан бюджет проекта Codex","billing_error"),
    ("organizationSpendLimitExceeded","Исчерпан бюджет организации Codex","billing_error"),
    ("gatewaySpendLimitExceeded","Исчерпан бюджет шлюза Codex","billing_error"),
    ("flexUnavailable","Режим Flex в Codex недоступен","unknown"),
    ("policyCapacityUnavailable","Недоступны ресурсы для проверки правил Codex","unknown"),
    ("cyberPolicy","Запрос отклонён по правилам кибербезопасности Codex","unknown"),
    ("bioPolicy","Запрос отклонён по правилам биобезопасности Codex","unknown"),
    ("misalignmentPolicyViolation","Codex остановил ход из-за нарушения правил поведения модели","unknown"),
    ("tooManyDenials","Слишком много отказов в разрешениях Codex","unknown"),
    ("inferenceHookDenied","Обработчик рабочей среды запретил запрос к модели Codex","unknown"),
    ("sandboxError","Ошибка изолированной среды Codex","unknown"),
    ("threadRollbackFailed","Не удалось откатить диалог Codex","unknown"),
    ("activeTurnNotSteerable","Текущий ход Codex не принимает дополнительные сообщения","invalid_request"),
];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_diagnostics() {
        for &(code, _, _) in REASONS {
            let d = Diagnosis::new(code, None).unwrap();
            assert_eq!(Diagnosis::parse(&d.summary()), Some(d));
            assert_ne!(d.category, "attempts");
        }
        for invalid in [
            "other:503",
            "serverOverloaded:000",
            "serverOverloaded:600",
            "serverOverloaded:+99",
            "httpConnectionFailed:503:x",
            "CANARY",
            "responseStreamDisconnected:0503",
        ] {
            assert!(Diagnosis::parse(&format!("codex:v1:{invalid}")).is_none());
        }
        for code in [
            "httpConnectionFailed",
            "responseStreamConnectionFailed",
            "responseStreamDisconnected",
            "responseTooManyFailedAttempts",
            "serverOverloaded",
            "internalServerError",
        ] {
            for s in 100..=599 {
                let d = Diagnosis::new(code, Some(s)).unwrap();
                assert_eq!(
                    matches!(d.category, "overloaded" | "server_error"),
                    s >= 500
                );
            }
        }
        for code in [
            "sandboxError",
            "bioPolicy",
            "badRequest",
            "sessionBudgetExceeded",
            "modelNotFound",
        ] {
            assert!(!matches!(
                Diagnosis::new(code, Some(503)).unwrap().category,
                "overloaded" | "server_error"
            ));
        }
        assert_eq!(
            Diagnosis::new("responseTooManyFailedAttempts", None)
                .unwrap()
                .category,
            "unknown"
        );
    }
}
