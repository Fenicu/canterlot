//! Чистое описание множественного вопроса Codex: проверка аргументов
//! динамического инструмента, карточка обычного вопроса и обратное
//! преобразование ответа по точным видимым подписям. Регистрации
//! инструмента и отправки успеха здесь нет.
//!
//! Вход уже разобран в `serde_json::Value`: повторяющиеся ключи одного
//! объекта и суррогатные пары потеряны разборщиком раньше нас, поэтому
//! дубликаты ключей этим модулем не обнаруживаются.

use canterlot_proto::requests::{AnswerValue, DecisionPayload};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
use unicode_normalization::UnicodeNormalization;

pub const TOOL_NAME: &str = "canterlot_ask_multiple_choice";
pub const TOOL_DESCRIPTION: &str = "Ask the owner one non-secret multiple-choice question with two to twelve options; the owner may select one or more options. The result contains only the selected option identifiers and grants no permission, secret, or setting change.";
pub const WORKER_QUESTION_ID: &str = "q0";
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 12;
pub const MAX_OPTION_ID_BYTES: usize = 64;
pub const MAX_QUESTION_BYTES: usize = 65_536;
pub const MAX_LABEL_BYTES: usize = 16_384;
/// Тот же предел, что у карточки вопроса Pi (`QUESTION_PAYLOAD_LIMIT`).
pub const MAX_SERIALIZED_BYTES: usize = 240_000;

const OPTION_ID_PATTERN: &str = "^[A-Za-z][A-Za-z0-9_-]*$";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultipleChoiceError {
    Malformed,
    UnknownField,
    InvalidQuestion,
    InvalidLabel,
    InvalidOptionId,
    DuplicateOptionId,
    AmbiguousLabel,
    OptionCount,
    TooLarge,
    WrongDecision,
    InvalidAnswer,
}

impl fmt::Display for MultipleChoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed multiple-choice arguments",
            Self::UnknownField => "unknown field in multiple-choice arguments",
            Self::InvalidQuestion => "invalid question text",
            Self::InvalidLabel => "invalid option label",
            Self::InvalidOptionId => "invalid option id",
            Self::DuplicateOptionId => "duplicate option id",
            Self::AmbiguousLabel => "ambiguous option label",
            Self::OptionCount => "option count out of range",
            Self::TooLarge => "multiple-choice arguments too large",
            Self::WrongDecision => "decision is not a question answer",
            Self::InvalidAnswer => "invalid multiple-choice answer",
        })
    }
}

impl std::error::Error for MultipleChoiceError {}

#[derive(Clone, PartialEq, Eq)]
pub struct MultipleChoiceOption {
    id: String,
    label: String,
}

impl MultipleChoiceOption {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl fmt::Debug for MultipleChoiceOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultipleChoiceOption")
            .field("id_bytes", &self.id.len())
            .field("label_bytes", &self.label.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MultipleChoiceQuestion {
    question: String,
    options: Vec<MultipleChoiceOption>,
}

impl MultipleChoiceQuestion {
    pub fn question(&self) -> &str {
        &self.question
    }
    pub fn options(&self) -> &[MultipleChoiceOption] {
        &self.options
    }
}

impl fmt::Debug for MultipleChoiceQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultipleChoiceQuestion")
            .field("question_bytes", &self.question.len())
            .field("option_count", &self.options.len())
            .finish_non_exhaustive()
    }
}

fn check_serialized(value: &Value) -> Result<(), MultipleChoiceError> {
    let bytes = serde_json::to_vec(value).map_err(|_| MultipleChoiceError::Malformed)?;
    if bytes.len() > MAX_SERIALIZED_BYTES {
        return Err(MultipleChoiceError::TooLarge);
    }
    Ok(())
}

// Невидимые по умолчанию кодпоинты переживают NFC и подпись не показывают:
// в проекции сравнения они снимаются, иначе «Да» и «Да» с хвостом из таких
// знаков выглядели бы одинаково, но вели в разные варианты.
fn is_default_ignorable(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

// Управляющие и невидимые приёмы не чинятся подменой, а отклоняются целиком:
// иначе подпись на экране и подпись для сравнения разойдутся. Селекторы
// вида эмодзи (FE0E/FE0F) здесь не запрещены: их допустимость по соседям
// проверяет `validate_display_text`, а в проекции они снимаются.
fn is_forbidden_char(ch: char) -> bool {
    if matches!(ch, '\u{fe0e}' | '\u{fe0f}') {
        return false;
    }
    ch.is_control()
        || is_default_ignorable(ch)
        || matches!(
            ch,
            '\u{2028}'..='\u{2029}' | '\u{2800}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}'
        )
}

fn validate_display_text(
    text: &str,
    max_bytes: usize,
    invalid: MultipleChoiceError,
) -> Result<(), MultipleChoiceError> {
    if text.len() > max_bytes {
        return Err(MultipleChoiceError::TooLarge);
    }
    let mut chars = text.chars();
    let (Some(first), Some(last)) = (chars.next(), text.chars().next_back()) else {
        return Err(invalid);
    };
    if first.is_whitespace() || last.is_whitespace() || text.chars().any(is_forbidden_char) {
        return Err(invalid);
    }
    // Селектор вида эмодзи допустим только сразу после видимого знака.
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if matches!(ch, '\u{fe0e}' | '\u{fe0f}')
            && prev.is_none_or(|p| p.is_whitespace() || is_default_ignorable(p) || p == '\u{2800}')
        {
            return Err(invalid);
        }
        prev = Some(ch);
    }
    // Текст только из пробелов и невидимых знаков не показывает ничего.
    if !text
        .chars()
        .any(|ch| !ch.is_whitespace() && !is_default_ignorable(ch) && ch != '\u{2800}')
    {
        return Err(invalid);
    }
    Ok(())
}

fn valid_option_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_OPTION_ID_BYTES
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// Сравнение только для коллизий: отображаемый текст не меняется.
fn normalized_label(label: &str) -> String {
    let visible: String = label
        .nfc()
        .filter(|ch| !is_default_ignorable(*ch) && *ch != '\u{2800}')
        .collect();
    let lowered: String = visible.chars().flat_map(char::to_lowercase).collect();
    let renorm: String = lowered.nfc().collect();
    renorm.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl MultipleChoiceQuestion {
    pub fn parse_arguments(value: &Value) -> Result<Self, MultipleChoiceError> {
        check_serialized(value)?;
        let object = value.as_object().ok_or(MultipleChoiceError::Malformed)?;
        if object
            .keys()
            .any(|k| !matches!(k.as_str(), "question" | "options"))
        {
            return Err(MultipleChoiceError::UnknownField);
        }
        let question = object
            .get("question")
            .and_then(Value::as_str)
            .ok_or(MultipleChoiceError::Malformed)?;
        let raw_options = object
            .get("options")
            .and_then(Value::as_array)
            .ok_or(MultipleChoiceError::Malformed)?;
        validate_display_text(
            question,
            MAX_QUESTION_BYTES,
            MultipleChoiceError::InvalidQuestion,
        )?;
        if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&raw_options.len()) {
            return Err(MultipleChoiceError::OptionCount);
        }
        let mut ids_exact = HashSet::new();
        let mut ids_lower = HashSet::new();
        let mut labels_normalized = HashSet::new();
        let mut options = Vec::with_capacity(raw_options.len());
        for raw in raw_options {
            let option = raw.as_object().ok_or(MultipleChoiceError::Malformed)?;
            if option.keys().any(|k| !matches!(k.as_str(), "id" | "label")) {
                return Err(MultipleChoiceError::UnknownField);
            }
            let id = option
                .get("id")
                .and_then(Value::as_str)
                .ok_or(MultipleChoiceError::Malformed)?;
            let label = option
                .get("label")
                .and_then(Value::as_str)
                .ok_or(MultipleChoiceError::Malformed)?;
            if !valid_option_id(id) {
                return Err(MultipleChoiceError::InvalidOptionId);
            }
            if !ids_exact.insert(id.to_owned()) || !ids_lower.insert(id.to_ascii_lowercase()) {
                return Err(MultipleChoiceError::DuplicateOptionId);
            }
            validate_display_text(label, MAX_LABEL_BYTES, MultipleChoiceError::InvalidLabel)?;
            if !labels_normalized.insert(normalized_label(label)) {
                return Err(MultipleChoiceError::AmbiguousLabel);
            }
            options.push(MultipleChoiceOption {
                id: id.to_owned(),
                label: label.to_owned(),
            });
        }
        let parsed = Self {
            question: question.to_owned(),
            options,
        };
        check_serialized(&parsed.card_payload())?;
        Ok(parsed)
    }

    pub fn card_payload(&self) -> Value {
        json!({
            "questions": [{
                "id": WORKER_QUESTION_ID,
                "text": self.question,
                "options": self.options.iter().map(|o| json!({"label": o.label})).collect::<Vec<_>>(),
                "multi_select": true,
                "allow_custom": false,
                "is_secret": false,
            }]
        })
    }

    pub fn map_decision(
        &self,
        decision: &DecisionPayload,
    ) -> Result<Vec<String>, MultipleChoiceError> {
        let DecisionPayload::Question { answers } = decision else {
            return Err(MultipleChoiceError::WrongDecision);
        };
        if answers.len() != 1
            || !crate::adapter::valid_decision("question", &self.card_payload(), decision)
        {
            return Err(MultipleChoiceError::InvalidAnswer);
        }
        let Some(AnswerValue::Multiple(labels)) = answers.get(WORKER_QUESTION_ID) else {
            return Err(MultipleChoiceError::InvalidAnswer);
        };
        if labels.is_empty() {
            return Err(MultipleChoiceError::InvalidAnswer);
        }
        let mut seen = HashSet::new();
        let mut selected = Vec::with_capacity(labels.len());
        for label in labels {
            if !seen.insert(label.as_str()) {
                return Err(MultipleChoiceError::InvalidAnswer);
            }
            let option = self
                .options
                .iter()
                .find(|option| option.label == *label)
                .ok_or(MultipleChoiceError::InvalidAnswer)?;
            selected.push(option.id.clone());
        }
        Ok(selected)
    }

    pub fn selected_output(
        &self,
        decision: &DecisionPayload,
    ) -> Result<Value, MultipleChoiceError> {
        Ok(json!({"selected": self.map_decision(decision)?}))
    }
}

/// Описание динамического инструмента для будущей регистрации в `thread/start`.
pub fn dynamic_tool() -> Value {
    json!({
        "type": "function",
        "name": TOOL_NAME,
        "description": TOOL_DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["question", "options"],
            "properties": {
                "question": {"type": "string", "minLength": 1, "maxLength": MAX_QUESTION_BYTES},
                "options": {
                    "type": "array",
                    "minItems": MIN_OPTIONS,
                    "maxItems": MAX_OPTIONS,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["id", "label"],
                        "properties": {
                            "id": {"type": "string", "minLength": 1, "maxLength": MAX_OPTION_ID_BYTES, "pattern": OPTION_ID_PATTERN},
                            "label": {"type": "string", "minLength": 1, "maxLength": MAX_LABEL_BYTES}
                        }
                    }
                }
            }
        },
        "outputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["selected"],
            "properties": {
                "selected": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_OPTIONS,
                    "uniqueItems": true,
                    "items": {"type": "string", "minLength": 1, "maxLength": MAX_OPTION_ID_BYTES, "pattern": OPTION_ID_PATTERN}
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::valid_decision;
    use std::collections::BTreeMap;

    fn valid_args() -> Value {
        json!({
            "question": "Pick deployment options?",
            "options": [
                {"id": "alpha", "label": "Alpha"},
                {"id": "beta", "label": "Beta"},
                {"id": "gamma", "label": "Gamma"}
            ]
        })
    }

    fn parse(value: &Value) -> Result<MultipleChoiceQuestion, MultipleChoiceError> {
        MultipleChoiceQuestion::parse_arguments(value)
    }

    fn question_decision(answers: BTreeMap<String, AnswerValue>) -> DecisionPayload {
        DecisionPayload::Question { answers }
    }

    fn multiple(labels: &[&str]) -> DecisionPayload {
        question_decision(BTreeMap::from([(
            WORKER_QUESTION_ID.to_owned(),
            AnswerValue::Multiple(labels.iter().map(|s| (*s).to_owned()).collect()),
        )]))
    }

    #[test]
    fn accepts_valid_arguments_card_and_answer() {
        let parsed = parse(&valid_args()).expect("valid arguments");
        assert_eq!(parsed.question(), "Pick deployment options?");
        assert_eq!(parsed.options().len(), 3);
        assert_eq!(parsed.options()[0].id(), "alpha");
        assert_eq!(parsed.options()[0].label(), "Alpha");

        let card = parsed.card_payload();
        let questions = card["questions"].as_array().expect("questions");
        assert_eq!(questions.len(), 1);
        let q = &questions[0];
        assert_eq!(q["id"], WORKER_QUESTION_ID);
        assert_eq!(q["text"], "Pick deployment options?");
        assert_eq!(q["multi_select"], true);
        assert_eq!(q["allow_custom"], false);
        assert_eq!(q["is_secret"], false);
        assert_eq!(q["options"][0]["label"], "Alpha");
        assert_eq!(q["options"][0].as_object().unwrap().len(), 1);
        assert!(serde_json::to_vec(&card).unwrap().len() <= MAX_SERIALIZED_BYTES);

        let decision = multiple(&["Gamma", "Alpha"]);
        assert!(valid_decision("question", &card, &decision));
        assert_eq!(
            parsed.map_decision(&decision).expect("mapped"),
            ["gamma", "alpha"]
        );
        assert_eq!(
            parsed.selected_output(&decision).expect("output"),
            json!({"selected": ["gamma", "alpha"]})
        );
    }

    #[test]
    fn dynamic_tool_schema_is_exact_and_grants_nothing() {
        let tool = dynamic_tool();
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], TOOL_NAME);
        assert_eq!(tool["name"], "canterlot_ask_multiple_choice");
        assert!(tool.get("namespace").is_none());
        let description = tool["description"].as_str().expect("description");
        assert!(description.contains("non-secret"));
        assert!(description.contains("grants no permission"));
        let input = &tool["inputSchema"];
        assert_eq!(input["type"], "object");
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(input["required"], json!(["question", "options"]));
        assert_eq!(
            input["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["options", "question"]
        );
        assert_eq!(input["properties"]["question"]["type"], "string");
        let options = &input["properties"]["options"];
        assert_eq!(options["type"], "array");
        assert_eq!(options["minItems"], MIN_OPTIONS);
        assert_eq!(options["maxItems"], MAX_OPTIONS);
        let item = &options["items"];
        assert_eq!(item["additionalProperties"], false);
        assert_eq!(item["required"], json!(["id", "label"]));
        assert_eq!(item["properties"]["id"]["pattern"], OPTION_ID_PATTERN);
        assert_eq!(item["properties"]["id"]["maxLength"], MAX_OPTION_ID_BYTES);
        assert_eq!(item["properties"]["label"]["type"], "string");
        let output = &tool["outputSchema"];
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(output["required"], json!(["selected"]));
        assert_eq!(output["properties"]["selected"]["minItems"], 1);
        assert_eq!(output["properties"]["selected"]["maxItems"], MAX_OPTIONS);
        assert_eq!(output["properties"]["selected"]["uniqueItems"], true);
    }

    #[test]
    fn rejects_unknown_top_level_fields_including_secret_flags() {
        for extra in [
            "is_secret",
            "isSecret",
            "allow_custom",
            "allow_other",
            "multi_select",
            "permissions",
            "namespace",
            "selected",
            "description",
        ] {
            let mut args = valid_args();
            args.as_object_mut()
                .unwrap()
                .insert(extra.into(), json!(true));
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::UnknownField),
                "extra field {extra}"
            );
        }
        let mut args = valid_args();
        args.as_object_mut().unwrap().remove("question");
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        assert_eq!(parse(&json!([])), Err(MultipleChoiceError::Malformed));
        assert_eq!(parse(&Value::Null), Err(MultipleChoiceError::Malformed));
    }

    #[test]
    fn rejects_wrong_types_and_option_unknown_fields() {
        let mut args = valid_args();
        args["question"] = json!(42);
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"] = json!({"id": "alpha"});
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"][0]["id"] = json!(1);
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"][0].as_object_mut().unwrap().remove("label");
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"][0]
            .as_object_mut()
            .unwrap()
            .insert("description".into(), json!("x"));
        assert_eq!(parse(&args), Err(MultipleChoiceError::UnknownField));
        let mut args = valid_args();
        args["options"][0] = json!("Alpha");
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
    }

    #[test]
    fn rejects_unsafe_or_duplicate_option_ids() {
        for bad_id in [
            "",
            "1alpha",
            "_alpha",
            "-alpha",
            "a b",
            "a/b",
            "a.b",
            "альфа",
            "a\u{200b}b",
        ] {
            let mut args = valid_args();
            args["options"][0]["id"] = json!(bad_id);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidOptionId),
                "id {bad_id:?}"
            );
        }
        let mut args = valid_args();
        args["options"][0]["id"] = json!("a".repeat(MAX_OPTION_ID_BYTES + 1));
        assert_eq!(parse(&args), Err(MultipleChoiceError::InvalidOptionId));

        let mut args = valid_args();
        args["options"][1]["id"] = json!("alpha");
        assert_eq!(parse(&args), Err(MultipleChoiceError::DuplicateOptionId));

        let mut args = valid_args();
        args["options"][1]["id"] = json!("ALPHA");
        assert_eq!(
            parse(&args),
            Err(MultipleChoiceError::DuplicateOptionId),
            "case-only id difference"
        );
    }

    #[test]
    fn rejects_blank_outer_whitespace_control_and_invisible_text() {
        for bad in [
            "",
            "   ",
            " Question?",
            "Question? ",
            "\u{a0}Question?",
            "Question?\n",
            "What\tis?",
            "What\u{0}is?",
            "What\u{202e}is?",
            "What\u{200b}is?",
            "What\u{feff}is?",
            "What\u{ad}is?",
        ] {
            let mut args = valid_args();
            args["question"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidQuestion),
                "question {bad:?}"
            );
            let mut args = valid_args();
            args["options"][0]["label"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidLabel),
                "label {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_labels_that_collide_after_display_normalization() {
        let cases: [[&str; 2]; 5] = [
            ["Alpha", "alpha"],
            ["Alpha", "Alpha"],
            ["A  B", "A B"],
            ["A B", "A\u{a0}B"],
            ["Cafe\u{301}", "Caf\u{e9}"],
        ];
        for [first, second] in cases {
            let mut args = valid_args();
            args["options"][0]["label"] = json!(first);
            args["options"][1]["label"] = json!(second);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::AmbiguousLabel),
                "labels {first:?} / {second:?}"
            );
        }
    }

    #[test]
    fn rejects_blank_fillers_and_default_ignorable_only_text() {
        for bad in [
            "\u{3164}",
            "\u{ffa0}",
            "\u{2800}",
            "\u{fe0f}",
            "\u{fe0e}",
            "\u{e0100}",
            "\u{e0001}",
            "\u{180b}",
            "\u{180d}",
            "\u{3164}\u{3164}",
            "\u{fe0f}\u{fe0f}",
            "Да\u{3164}",
            "Да\u{2800}",
            "Да\u{ffa0}",
            "Да\u{e0061}",
            "Да\u{e0100}",
            "Да\u{180b}",
            "Да\u{180c}",
            "Да\u{180f}",
            "\u{e0061}Да",
        ] {
            let mut args = valid_args();
            args["options"][0]["label"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidLabel),
                "label {bad:?}"
            );
        }
        for bad in ["\u{3164}", "\u{2800}", "\u{fe0f}", "\u{e0100}", "\u{180b}"] {
            let mut args = valid_args();
            args["question"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidQuestion),
                "question {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_labels_colliding_after_stripping_default_ignorables() {
        for [first, second] in [
            ["Да", "Да\u{fe0f}"],
            ["Да\u{fe0f}", "Да"],
            ["Сердце \u{2764}\u{fe0f}", "Сердце \u{2764}"],
        ] {
            let mut args = valid_args();
            args["options"][0]["label"] = json!(first);
            args["options"][1]["label"] = json!(second);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::AmbiguousLabel),
                "labels {first:?} / {second:?}"
            );
        }
        let mut args = valid_args();
        args["options"][1]["label"] = json!("Да\u{e0061}");
        args["options"][0]["label"] = json!("Да");
        assert_eq!(parse(&args), Err(MultipleChoiceError::InvalidLabel));
    }

    #[test]
    fn accepts_legitimate_cyrillic_combining_and_emoji_variation() {
        let args = json!({
            "question": "Выберите варианты?",
            "options": [
                {"id": "da", "label": "Да"},
                {"id": "net", "label": "Нет"},
                {"id": "cafe", "label": "Cafe\u{301}"},
                {"id": "heart", "label": "Сердце \u{2764}\u{fe0f}"},
                {"id": "fly", "label": "Самолёт \u{2708}\u{fe0f}"}
            ]
        });
        let parsed = parse(&args).expect("legitimate text");
        // Отображаемая подпись не переписывается: вариант селектора остаётся.
        assert_eq!(
            parsed.card_payload()["questions"][0]["options"][3]["label"],
            "Сердце \u{2764}\u{fe0f}"
        );
        assert_eq!(
            parsed.map_decision(&multiple(&["Cafe\u{301}", "Сердце \u{2764}\u{fe0f}", "Да"])),
            Ok(vec!["cafe".to_owned(), "heart".to_owned(), "da".to_owned()])
        );
    }

    #[test]
    fn rejects_option_counts_outside_two_to_twelve() {
        let mut args = valid_args();
        args["options"] = json!([{"id": "alpha", "label": "Alpha"}]);
        assert_eq!(parse(&args), Err(MultipleChoiceError::OptionCount));
        let mut args = valid_args();
        args["options"] = Value::Array(
            (0..13)
                .map(|i| json!({"id": format!("opt{i}"), "label": format!("Option {i}")}))
                .collect(),
        );
        assert_eq!(parse(&args), Err(MultipleChoiceError::OptionCount));
        // Boundary counts are accepted.
        let mut two = valid_args();
        two["options"].as_array_mut().unwrap().truncate(2);
        assert!(parse(&two).is_ok());
        let mut twelve = valid_args();
        twelve["options"] = Value::Array(
            (0..12)
                .map(|i| json!({"id": format!("opt{i}"), "label": format!("Option {i}")}))
                .collect(),
        );
        assert!(parse(&twelve).is_ok());
    }

    #[test]
    fn rejects_byte_bounds_and_overall_serialized_size() {
        let mut args = valid_args();
        args["question"] = json!("a".repeat(MAX_QUESTION_BYTES + 1));
        assert_eq!(parse(&args), Err(MultipleChoiceError::TooLarge));

        let mut args = valid_args();
        args["options"][0]["label"] = json!("a".repeat(MAX_LABEL_BYTES + 1));
        assert_eq!(parse(&args), Err(MultipleChoiceError::TooLarge));

        // Each field is within its own bound, together over the card ceiling.
        let mut args = valid_args();
        args["question"] = json!("q".repeat(MAX_QUESTION_BYTES));
        args["options"] = Value::Array(
            (0..12)
                .map(|i| {
                    let mut label = format!("L{i:02}-");
                    label.push_str(&"b".repeat(MAX_LABEL_BYTES - label.len()));
                    json!({"id": format!("opt{i}"), "label": label})
                })
                .collect(),
        );
        assert_eq!(parse(&args), Err(MultipleChoiceError::TooLarge));
    }

    #[test]
    fn answer_mapping_rejects_wrong_kind_and_forged_answers() {
        let parsed = parse(&valid_args()).expect("valid");
        let permission = DecisionPayload::Permission {
            behavior: canterlot_proto::requests::PermissionBehavior::Allow,
            message: None,
        };
        assert_eq!(
            parsed.map_decision(&permission),
            Err(MultipleChoiceError::WrongDecision)
        );

        let single = question_decision(BTreeMap::from([(
            WORKER_QUESTION_ID.to_owned(),
            AnswerValue::Single("Alpha".into()),
        )]));
        assert_eq!(
            parsed.map_decision(&single),
            Err(MultipleChoiceError::InvalidAnswer)
        );

        for labels in [
            vec![],
            vec!["Alpha", "Alpha"],
            vec!["alpha"],
            vec!["Forged"],
            vec!["Custom text"],
            vec![" Alpha"],
            vec!["alpha"],
            vec!["Cafe\u{301}"],
        ] {
            assert_eq!(
                parsed.map_decision(&multiple_owned(&labels)),
                Err(MultipleChoiceError::InvalidAnswer),
                "labels {labels:?}"
            );
        }

        let wrong_id = question_decision(BTreeMap::from([(
            "q1".to_owned(),
            AnswerValue::Multiple(vec!["Alpha".into()]),
        )]));
        assert_eq!(
            parsed.map_decision(&wrong_id),
            Err(MultipleChoiceError::InvalidAnswer)
        );

        let mut extra = multiple(&["Alpha"]);
        if let DecisionPayload::Question { answers } = &mut extra {
            answers.insert("q1".to_owned(), AnswerValue::Multiple(vec!["Beta".into()]));
        }
        assert_eq!(
            parsed.map_decision(&extra),
            Err(MultipleChoiceError::InvalidAnswer)
        );
        assert_eq!(
            parsed.map_decision(&question_decision(BTreeMap::new())),
            Err(MultipleChoiceError::InvalidAnswer)
        );
    }

    fn multiple_owned(labels: &[&str]) -> DecisionPayload {
        multiple(labels)
    }

    #[test]
    fn answer_mapping_requires_exact_label_not_a_unicode_variant() {
        let args = json!({
            "question": "Pick?",
            "options": [
                {"id": "cafe", "label": "Caf\u{e9}"},
                {"id": "tea", "label": "Tea"}
            ]
        });
        let parsed = parse(&args).expect("valid");
        assert_eq!(
            parsed.map_decision(&multiple(&["Caf\u{e9}", "Tea"])),
            Ok(vec!["cafe".to_owned(), "tea".to_owned()])
        );
        assert_eq!(
            parsed.map_decision(&multiple(&["Cafe\u{301}"])),
            Err(MultipleChoiceError::InvalidAnswer)
        );
        assert_eq!(
            parsed.map_decision(&multiple(&["CAF\u{c9}"])),
            Err(MultipleChoiceError::InvalidAnswer)
        );
    }

    #[test]
    fn debug_does_not_reflect_question_or_labels() {
        let parsed = parse(&valid_args()).expect("valid");
        let rendered = format!("{parsed:?} {:?}", parsed.options()[0]);
        assert!(!rendered.contains("Pick deployment options?"));
        assert!(!rendered.contains("Alpha"));
        assert!(!rendered.contains("alpha"));
    }
}
