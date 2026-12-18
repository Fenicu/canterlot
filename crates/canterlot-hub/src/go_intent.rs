//! Проводная форма выбора подписки OpenCode Go: явная пара или Авто.
//! Пустое поле означает прежний путь, а не Авто; значения проверяются до
//! сохранения политики и до выдачи назначения.

use canterlot_proto::limits::valid_account;
use serde::{Deserialize, Deserializer, Serialize, de};
use utoipa::ToSchema;

use crate::session_tools::go_selection::AccountIntent;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoIntentKind {
    Explicit,
    Auto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GoIntentInput {
    pub kind: GoIntentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl<'de> Deserialize<'de> for GoIntentInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct InputVisitor;
        impl<'de> de::Visitor<'de> for InputVisitor {
            type Value = GoIntentInput;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("go_intent object with kind and optional string account")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut kind: Option<GoIntentKind> = None;
                let mut account: Option<String> = None;
                let mut seen_account = false;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "account" => {
                            if seen_account {
                                return Err(de::Error::duplicate_field("account"));
                            }
                            seen_account = true;
                            let value: Option<String> = map.next_value()?;
                            let Some(value) = value else {
                                return Err(de::Error::custom(
                                    "go_intent account must be a string, not null",
                                ));
                            };
                            account = Some(value);
                        }
                        other => {
                            return Err(de::Error::unknown_field(other, &["kind", "account"]));
                        }
                    }
                }
                let kind = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                Ok(GoIntentInput { kind, account })
            }
        }
        deserializer.deserialize_map(InputVisitor)
    }
}

impl GoIntentInput {
    pub fn explicit(account: impl Into<String>) -> Self {
        Self {
            kind: GoIntentKind::Explicit,
            account: Some(account.into()),
        }
    }

    pub fn auto() -> Self {
        Self {
            kind: GoIntentKind::Auto,
            account: None,
        }
    }

    pub fn validate_shape(&self) -> Result<(), &'static str> {
        match self.kind {
            GoIntentKind::Explicit => match self.account.as_deref() {
                Some(account) if valid_account(account) => Ok(()),
                _ => Err("invalid_go_intent_account"),
            },
            GoIntentKind::Auto => {
                if self.account.is_some() {
                    Err("go_intent_auto_has_account")
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Намерение допустимо только у модели Go на одном из двух харнессов,
    /// которые объявляют именованные профили.
    pub fn validate_for(&self, harness: &str, model: &str) -> Result<(), &'static str> {
        self.validate_shape()?;
        if !matches!(harness, "pi" | "opencode") || !model.starts_with("opencode-go/") {
            return Err("go_intent_non_go");
        }
        Ok(())
    }

    pub fn to_intent(&self) -> AccountIntent {
        match self.kind {
            GoIntentKind::Explicit => {
                AccountIntent::Explicit(self.account.clone().unwrap_or_default())
            }
            GoIntentKind::Auto => AccountIntent::Auto,
        }
    }

    pub fn from_intent(intent: &AccountIntent) -> Option<Self> {
        match intent {
            AccountIntent::Explicit(account) => Some(Self::explicit(account.clone())),
            AccountIntent::Auto => Some(Self::auto()),
            AccountIntent::Absent => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_with_null_account_is_not_the_same_as_omitted() {
        let rejected = serde_json::from_str::<GoIntentInput>(r#"{"kind":"auto","account":null}"#);
        assert!(rejected.is_err(), "account:null must be rejected");
        let omitted = serde_json::from_str::<GoIntentInput>(r#"{"kind":"auto"}"#).expect("auto");
        assert_eq!(omitted, GoIntentInput::auto());
        let explicit =
            serde_json::from_str::<GoIntentInput>(r#"{"kind":"explicit","account":"go-primary"}"#)
                .expect("explicit");
        assert_eq!(explicit, GoIntentInput::explicit("go-primary"));
        assert!(
            serde_json::from_str::<GoIntentInput>(r#"{"kind":"explicit"}"#)
                .expect("shape checked later")
                .validate_shape()
                .is_err()
        );
    }
}
