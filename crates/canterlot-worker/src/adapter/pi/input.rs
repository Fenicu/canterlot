//! Ввод Pi: кадры `prompt` и `steer` с идентификатором команды. `prompt` служит
//! живым доказательством приёма, `steer` — только записью в stdin: доказательство
//! доставки приходит пользовательским сообщением на границе шага.
//!
//! Путь каждого вложения идёт строкой в тексте, как у Codex и OpenCode: агент
//! открывает файл инструментом. Картинка вдобавок уходит блоком `image`, если
//! модель её принимает и файл в пределах крышки; иначе остаётся только путь.

use crate::{
    adapter::{LocalFile, Transmission, codex::input::attachment_lines},
    attachments::NativeAttachments,
};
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

/// Идентификатор ручного сжатия: ответ Pi приходит без id события, поэтому
/// команда ждёт точный ответ на свой уникальный запрос.
pub fn compact_id(command: Uuid, seq: u64) -> String {
    format!("m_{command}_{seq}")
}

fn inline_image(file: &LocalFile) -> bool {
    file.image && IMAGE_MIMES.contains(&file.mime.as_str()) && file.size <= MAX_IMAGE_BYTES
}

fn encoded_image(bytes: &[u8], mime: &str) -> Value {
    json!({
        "type": "image",
        "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        "mimeType": mime,
    })
}

/// Картинка для нативного блока. Неподходящий, большой или нечитаемый файл
/// остаётся только путём в тексте: отказывать во вложении целиком нельзя.
fn image_block(file: &LocalFile) -> Option<Value> {
    if !inline_image(file) {
        return None;
    }
    let bytes = fs::read(&file.path).ok()?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return None;
    }
    Some(encoded_image(&bytes, &file.mime))
}

/// Кадр `prompt` или `steer`: текст с путями вложений и, если модель принимает
/// картинки, нативные блоки `image`.
pub fn prompt_frame(input: &Transmission, attach_images: bool) -> Result<Value, &'static str> {
    let mut parts = Vec::new();
    if !input.text.is_empty() {
        parts.push(input.text.clone());
    }
    if !input.files.is_empty() {
        parts.push(attachment_lines(&input.files).map_err(|_| "attachment_unreadable")?);
    }
    let text = parts.join("\n\n");
    if text.len() > MAX_INPUT_TEXT_BYTES {
        return Err("input_too_long");
    }
    let mut body = json!({"message": text});
    if attach_images {
        let images: Vec<Value> = input.files.iter().filter_map(image_block).collect();
        if !images.is_empty() {
            body["images"] = Value::Array(images);
        }
    }
    Ok(body)
}

pub(super) async fn native_frame(
    input: &Transmission,
    attach_images: bool,
    attachments: &NativeAttachments,
) -> Result<Value, &'static str> {
    let mut body = prompt_frame(input, false)?;
    let bytes = attachments
        .read_verified(&input.files, move |file| {
            attach_images && inline_image(file)
        })
        .await?;
    if bytes.iter().any(Option::is_some) {
        let mimes: Vec<_> = input.files.iter().map(|file| file.mime.clone()).collect();
        let images = tokio::task::spawn_blocking(move || {
            bytes
                .into_iter()
                .zip(mimes)
                .filter_map(|(bytes, mime)| bytes.map(|bytes| encoded_image(&bytes, &mime)))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|_| "attachment_unreadable")?;
        body["images"] = Value::Array(images);
    }
    Ok(body)
}

pub fn steer_frame(input: &Transmission, attach_images: bool) -> Result<Value, &'static str> {
    prompt_frame(input, attach_images)
}

/// Текст, который Pi покажет пользовательским сообщением: доказательство
/// вливания сверяется с ним, а не с исходными словами владельца.
pub fn visible_text(body: &Value) -> String {
    body.get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn written(dir: &TempDir, name: &str, bytes: &[u8], mime: &str, image: bool) -> LocalFile {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        LocalFile {
            path,
            name: name.into(),
            mime: mime.into(),
            size: bytes.len() as u64,
            image,
        }
    }

    #[test]
    fn picture_goes_as_a_path_and_a_native_image() {
        let dir = TempDir::new().unwrap();
        let picture = written(&dir, "one.png", b"abc", "image/png", true);
        let body = prompt_frame(&input("look", vec![picture]), true).unwrap();
        let text = body["message"].as_str().unwrap();
        assert!(text.starts_with("look\n\n"), "{text}");
        assert!(text.contains("one.png (image/png, 3 bytes):"), "{text}");
        assert!(text.contains(dir.path().join("one.png").to_string_lossy().as_ref()));
        assert_eq!(
            body["images"],
            json!([{"type": "image", "data": "YWJj", "mimeType": "image/png"}])
        );
    }

    #[tokio::test]
    async fn review_336_native_frame_encodes_only_verified_bytes() {
        use canterlot_proto::worker::v1::{AttachmentRef, ContentBlock, content_block::Block};

        let exec = TempDir::new().unwrap();
        let directory = exec.path().join("attachments");
        fs::create_dir(&directory).unwrap();
        let id = Uuid::now_v7();
        let name = "image.png";
        let path = directory.join(crate::attachments::safe_file_name(id, name));
        fs::write(&path, b"abc").unwrap();
        let file = LocalFile {
            path: path.clone(),
            ..file(name, "image/png", 3, true)
        };
        let input = input("", vec![file]);
        let attachments = NativeAttachments::new(
            exec.path(),
            &[ContentBlock {
                block: Some(Block::Attachment(AttachmentRef {
                    attachment_id: id.to_string(),
                    name: name.into(),
                    mime: "image/png".into(),
                    size: 3,
                    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                        .into(),
                    image: true,
                })),
            }],
        );
        let body = native_frame(&input, true, &attachments).await.unwrap();
        assert_eq!(
            body["images"],
            json!([{"type": "image", "data": "YWJj", "mimeType": "image/png"}])
        );
        fs::write(path, b"xyz").unwrap();
        assert_eq!(
            native_frame(&input, true, &attachments).await,
            Err("attachment_unreadable")
        );
        assert_eq!(
            native_frame(&input, false, &attachments).await,
            Err("attachment_unreadable")
        );
    }

    #[test]
    fn two_images_keep_their_order() {
        let dir = TempDir::new().unwrap();
        let body = prompt_frame(
            &input(
                "look",
                vec![
                    written(&dir, "one.png", b"one", "image/png", true),
                    written(&dir, "two.png", b"two", "image/png", true),
                ],
            ),
            true,
        )
        .unwrap();
        let images = body["images"].as_array().unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0]["data"], "b25l");
        assert_eq!(images[1]["data"], "dHdv");
    }

    #[test]
    fn dull_files_and_rejected_images_go_only_as_paths() {
        let dir = TempDir::new().unwrap();
        for files in [
            vec![file("report.pdf", "application/pdf", 10, false)],
            vec![
                written(&dir, "huge.png", b"tiny", "image/png", true)
                    .with_size(MAX_IMAGE_BYTES + 1),
            ],
            vec![file("raw.bin", "image/png", 10, false)],
        ] {
            let body = prompt_frame(&input("look", files), true).unwrap();
            assert!(body.get("images").is_none(), "{body}");
            let text = body["message"].as_str().unwrap();
            assert!(text.contains("look\n\n"), "{text}");
            assert!(text.contains(" bytes): /"), "{text}");
        }
    }

    #[test]
    fn a_model_without_image_input_gets_only_the_path() {
        let dir = TempDir::new().unwrap();
        let body = prompt_frame(
            &input(
                "look",
                vec![written(&dir, "one.png", b"abc", "image/png", true)],
            ),
            false,
        )
        .unwrap();
        assert!(body.get("images").is_none());
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("one.png (image/png, 3 bytes):")
        );
    }

    #[test]
    fn steer_frame_carries_the_same_text_and_images() {
        let dir = TempDir::new().unwrap();
        let input = input(
            "look",
            vec![written(&dir, "one.png", b"abc", "image/png", true)],
        );
        let prompt = prompt_frame(&input, true).unwrap();
        let steer = steer_frame(&input, true).unwrap();
        assert_eq!(prompt, steer);
    }

    #[test]
    fn only_overlong_text_is_refused() {
        assert_eq!(
            prompt_frame(&input(&"я".repeat(MAX_INPUT_TEXT_BYTES), Vec::new()), true),
            Err("input_too_long")
        );
        // Пути вложений добавляются до проверки длины.
        let dir = TempDir::new().unwrap();
        let picture = written(&dir, "one.png", b"abc", "image/png", true);
        let text = "я".repeat(MAX_INPUT_TEXT_BYTES - 8);
        assert_eq!(
            prompt_frame(&input(&text, vec![picture]), true),
            Err("input_too_long")
        );
    }

    impl LocalFile {
        fn with_size(mut self, size: u64) -> Self {
            self.size = size;
            self
        }
    }
}
