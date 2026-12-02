//! Ввод Pi: кадры `prompt` и `steer` с идентификатором команды. `prompt` служит
//! живым доказательством приёма, `steer` — только записью в stdin: доказательство
//! доставки приходит пользовательским сообщением на границе шага.
//!
//! Картинки уходят блоками `image` с base64 и MIME. Файл, который Pi не покажет
//! модели, отклоняется до отправки: молча потерять вложение нельзя.

use crate::adapter::{LocalFile, Transmission};
use base64::Engine as _;
use canterlot_proto::limits::MAX_INPUT_TEXT_BYTES;
use serde_json::{Value, json};
use std::fs;
use uuid::Uuid;

/// Крышка canterlot на одно изображение. Pi сам уменьшает большие картинки, но
/// пересылать десятки мегабайт base64 через кадр незачем.
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Идентификатор кадра `prompt`: тот же, что у ответа, поэтому приём доказан
/// только ответом на этот id в этом процессе.
pub fn proof_id(command: Uuid, attempt: u32) -> String {
    format!("c_{command}_{attempt}")
}

/// Идентификатор кадра `steer`: ответ подтверждает только постановку в очередь,
/// доставку доказывает пользовательское сообщение.
pub fn steer_id(command: Uuid, attempt: u32) -> String {
    format!("s_{command}_{attempt}")
}

fn image_block(file: &LocalFile) -> Result<Value, &'static str> {
    if !file.image || !IMAGE_MIMES.contains(&file.mime.as_str()) || file.size > MAX_IMAGE_BYTES {
        return Err("attachment_unreadable");
    }
    let bytes = fs::read(&file.path).map_err(|_| "attachment_unreadable")?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err("attachment_unreadable");
    }
    Ok(json!({
        "type": "image",
        "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        "mimeType": file.mime,
    }))
}

fn body(input: &Transmission) -> Result<Value, &'static str> {
    if input.text.len() > MAX_INPUT_TEXT_BYTES {
        return Err("input_too_long");
    }
    let mut body = json!({"message": input.text});
    if !input.files.is_empty() {
        let images = input
            .files
            .iter()
            .map(image_block)
            .collect::<Result<Vec<_>, _>>()?;
        body["images"] = Value::Array(images);
    }
    Ok(body)
}

pub fn prompt_frame(input: &Transmission) -> Result<Value, &'static str> {
    body(input)
}

pub fn steer_frame(input: &Transmission) -> Result<Value, &'static str> {
    body(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::LocalFile;
    use std::path::Path;
    use tempfile::TempDir;

    fn file(name: &str, mime: &str, size: u64, image: bool) -> LocalFile {
        LocalFile {
            path: Path::new("/data/attachments").join(name),
            name: name.into(),
            mime: mime.into(),
            size,
            image,
        }
    }

    fn input(text: &str, files: Vec<LocalFile>) -> Transmission {
        Transmission {
            command_id: Uuid::now_v7(),
            attempt: 1,
            text: text.into(),
            files,
            settings: None,
        }
    }

    fn written(dir: &TempDir, name: &str, bytes: &[u8]) -> LocalFile {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        LocalFile {
            path,
            name: name.into(),
            mime: "image/png".into(),
            size: bytes.len() as u64,
            image: true,
        }
    }

    #[test]
    fn one_image_goes_into_the_prompt_frame() {
        let dir = TempDir::new().unwrap();
        let body = prompt_frame(&input("look", vec![written(&dir, "one.png", b"abc")])).unwrap();
        assert_eq!(body["message"], "look");
        assert_eq!(
            body["images"],
            json!([{"type": "image", "data": "YWJj", "mimeType": "image/png"}])
        );
    }

    #[test]
    fn two_images_keep_their_order() {
        let dir = TempDir::new().unwrap();
        let body = prompt_frame(&input(
            "look",
            vec![
                written(&dir, "one.png", b"one"),
                written(&dir, "two.png", b"two"),
            ],
        ))
        .unwrap();
        let images = body["images"].as_array().unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0]["data"], "b25l");
        assert_eq!(images[1]["data"], "dHdv");
    }

    #[test]
    fn steer_frame_carries_images_like_prompt() {
        let dir = TempDir::new().unwrap();
        let body = steer_frame(&input("look", vec![written(&dir, "one.png", b"abc")])).unwrap();
        assert_eq!(body["message"], "look");
        assert_eq!(body["images"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn unsupported_attachments_and_oversize_inputs_are_refused() {
        let dir = TempDir::new().unwrap();
        for files in [
            vec![file("report.pdf", "application/pdf", 10, false)],
            vec![file("raw.bin", "image/png", 10, false)],
            vec![file("huge.png", "image/png", MAX_IMAGE_BYTES + 1, true)],
        ] {
            assert_eq!(
                prompt_frame(&input("look", files)),
                Err("attachment_unreadable")
            );
        }
        assert_eq!(
            prompt_frame(&input(&"я".repeat(MAX_INPUT_TEXT_BYTES), Vec::new())),
            Err("input_too_long")
        );
        let _ = dir;
    }
}
