//! Ввод Pi: кадр `prompt` с идентификатором команды, который служит живым
//! доказательством приёма. Вложений в фазе A нет: они появятся вместе с картинками.

use crate::adapter::Transmission;
use canterlot_proto::limits::MAX_INPUT_TEXT_BYTES;
use serde_json::{Value, json};
use uuid::Uuid;

/// Идентификатор кадра `prompt`: тот же, что у ответа, поэтому приём доказан
/// только ответом на этот id в этом процессе.
pub fn proof_id(command: Uuid, attempt: u32) -> String {
    format!("c_{command}_{attempt}")
}

pub fn prompt_frame(input: &Transmission) -> Result<Value, &'static str> {
    if input.text.len() > MAX_INPUT_TEXT_BYTES {
        return Err("input_too_long");
    }
    Ok(json!({
        "message": input.text,
    }))
}
