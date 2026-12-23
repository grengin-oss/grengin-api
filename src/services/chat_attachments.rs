// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};
use uuid::Uuid;

use crate::{
    config::setting::{AttachmentSettings, MAX_ATTACHMENTS_PER_REQUEST},
    dto::{chat_stream::MessageRequest, files::File, models::GlobalAttachments, prompt::Prompt},
    error::AppError,
    models::files,
    services::file_storage::{file_is_available, read_model_bytes, uploaded_files_for_user},
    state::SharedState,
};

type StoredFiles = HashMap<Uuid, files::Model>;

// Image generation reads stored IDs even when the caller supplies inline bytes. Validate
// those IDs too, before the request can create a conversation or persist a message.
pub async fn validate_incoming_attachments(
    state: &SharedState,
    user_id: Uuid,
    messages: &mut [MessageRequest],
    image_generation: bool,
) -> Result<(), AppError> {
    ensure_attachment_counts(messages)?;
    let ids = incoming_stored_ids(messages, image_generation);
    let stored = uploaded_files_for_user(&state.database, user_id, &ids).await?;
    if !attachments_accepted(
        &state.settings.attachments,
        messages,
        image_generation,
        &stored,
    )? {
        return Err(AppError::ValidationInvalidField { field: "files" });
    }
    for model in stored.values() {
        if !file_is_available(&state.settings.file_storage_root, model).await? {
            return Err(AppError::ResourceNotFound);
        }
    }
    if image_generation {
        canonicalize_stored_files(messages, &stored)?;
    }
    Ok(())
}

fn canonicalize_stored_files(
    messages: &mut [MessageRequest],
    stored: &StoredFiles,
) -> Result<(), AppError> {
    for file in messages.iter_mut().flat_map(|message| &mut message.files) {
        let record = stored.get(&file.id).ok_or(AppError::ResourceNotFound)?;
        file.name = record.name.clone();
        file.content_type = record.content_type.clone();
        file.base64 = None;
        file.openai_id = None;
        file.size = usize::try_from(record.size).ok();
    }
    Ok(())
}

const MAX_REQUEST_ATTACHMENT_BYTES: u64 = 200 * 1024 * 1024;

pub fn global_attachments(settings: &AttachmentSettings) -> GlobalAttachments {
    GlobalAttachments {
        accepted_types: settings.accepted_types.clone(),
        max_file_size_bytes: settings.max_file_bytes,
        max_files_per_message: settings.max_files_per_message,
    }
}

// Image generation reads stored files by id even when inline bytes are supplied (the same
// rule as incoming_stored_ids), so those files are judged by their stored record.
fn uses_stored_bytes(file: &File, image_generation: bool) -> bool {
    image_generation || file.base64.is_none()
}

// Every message in the request is new: it is saved and sent to the model. History is read
// from the database, so tightening a limit never breaks earlier turns. A file attached to
// several messages is sent once per message, so each use counts towards the request total.
fn attachments_accepted(
    policy: &AttachmentSettings,
    messages: &[MessageRequest],
    image_generation: bool,
    stored: &StoredFiles,
) -> Result<bool, AppError> {
    if messages
        .iter()
        .any(|message| message.files.len() > policy.max_files_per_message)
    {
        return Ok(false);
    }
    let mut total = 0u64;
    for file in messages.iter().flat_map(|message| &message.files) {
        let (size, content_type, name) = match file.base64.as_deref() {
            Some(data) if !uses_stored_bytes(file, image_generation) => (
                if data.len() as u64 > max_inline_len(policy.max_file_bytes) {
                    u64::MAX
                } else {
                    inline_size(data)
                },
                &file.content_type,
                &file.name,
            ),
            _ => {
                let record = stored.get(&file.id).ok_or(AppError::ResourceNotFound)?;
                (stored_size(record), &record.content_type, &record.name)
            }
        };
        total = total.saturating_add(size);
        if size > policy.max_file_bytes
            || total > MAX_REQUEST_ATTACHMENT_BYTES
            || !accepts_type(&policy.accepted_types, content_type, name)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn stored_size(record: &files::Model) -> u64 {
    record.size.max(0) as u64
}

// The longest text an allowed file can take inline: its base64, a line break (CRLF) every 76
// characters as MIME encoders write it, and a data: header. Anything longer is refused before it
// is parsed, so whitespace or a long header cannot hide extra bytes.
fn max_inline_len(max_file_bytes: u64) -> u64 {
    let encoded = max_file_bytes.div_ceil(3).saturating_mul(4);
    encoded
        .saturating_add(encoded.div_ceil(76).saturating_mul(2))
        .saturating_add(MAX_DATA_HEADER_LEN + "data:,".len() as u64)
}

const MAX_DATA_HEADER_LEN: u64 = 256;

fn inline_size(data: &str) -> u64 {
    let payload = if let Some(rest) = data.strip_prefix("data:") {
        let Some((header, payload)) = rest.split_once(',') else {
            return u64::MAX;
        };
        if header.len() as u64 > MAX_DATA_HEADER_LEN || !header.ends_with(";base64") {
            return u64::MAX;
        }
        payload
    } else {
        data
    };
    let mut encoded = 0u64;
    let mut padding = 0u64;
    for byte in payload.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        } else if byte == b'=' {
            padding += 1;
            if padding > 2 {
                return u64::MAX;
            }
        } else if padding == 0 && (byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/') {
            encoded += 1;
        } else {
            return u64::MAX;
        }
    }
    if encoded % 4 == 1
        || (padding > 0 && (!(encoded + padding).is_multiple_of(4) || encoded % 4 + padding != 4))
    {
        return u64::MAX;
    }
    encoded * 3 / 4
}

fn accepts_type(accepted: &[String], content_type: &str, name: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let name = name.to_lowercase();
    accepted.iter().any(|token| {
        if token == "*/*" {
            true
        } else if token.starts_with('.') {
            name.len() > token.len() && name.ends_with(token.as_str())
        } else if let Some(top) = token.strip_suffix("/*") {
            mime.split_once('/').is_some_and(|(kind, _)| kind == top)
        } else {
            mime == *token
        }
    })
}

fn ensure_attachment_counts(messages: &[MessageRequest]) -> Result<(), AppError> {
    let mut total = 0;
    for message in messages {
        total += message.files.len();
        let mut seen = HashSet::with_capacity(message.files.len());
        if total > MAX_ATTACHMENTS_PER_REQUEST
            || !message.files.iter().all(|file| seen.insert(file.id))
        {
            return Err(AppError::ValidationInvalidField { field: "files" });
        }
    }
    Ok(())
}

fn incoming_stored_ids(messages: &[MessageRequest], image_generation: bool) -> Vec<Uuid> {
    messages
        .iter()
        .flat_map(|message| &message.files)
        .filter(|file| uses_stored_bytes(file, image_generation))
        .map(|file| file.id)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unsendable {
    Missing,
    OverLimit,
}

// Also used for attachments left behind while the history is loaded.
pub fn note_attachment_over_limit(text: &mut String, name: &str) {
    note_unsendable(text, name, Unsendable::OverLimit);
}

fn note_unsendable(text: &mut String, name: &str, reason: Unsendable) {
    let reason = match reason {
        Unsendable::Missing => "is no longer available",
        Unsendable::OverLimit => "was left out because the chat's attachments are too large",
    };
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&format!("[The attachment \"{name}\" {reason}.]"));
}

pub fn encoded_size(base64_len: u64) -> u64 {
    base64_len / 4 * 3
}

// What the attachments saved inside earlier messages may take, before any of them is read: the
// request's own inline files are already in memory. Image generation doesn't send the history.
pub fn history_attachment_budget(messages: &[MessageRequest], image_generation: bool) -> u64 {
    if image_generation {
        return 0;
    }
    let inline: u64 = messages
        .iter()
        .flat_map(|message| &message.files)
        .filter_map(|file| file.base64.as_ref())
        .map(|data| encoded_size(data.len() as u64))
        .sum();
    MAX_REQUEST_ATTACHMENT_BYTES.saturating_sub(inline)
}

// `left` is how many more attachment bytes the model request may carry.
fn reserve(stored: &StoredFiles, file: &File, left: &mut u64) -> Result<(), Unsendable> {
    let size = match (&file.base64, stored.get(&file.id)) {
        (Some(data), _) => encoded_size(data.len() as u64),
        (None, Some(record)) => stored_size(record),
        (None, None) => return Err(Unsendable::Missing),
    };
    *left = left.checked_sub(size).ok_or(Unsendable::OverLimit)?;
    Ok(())
}

// False when the bytes are gone from disk.
async fn read_stored_file(
    root: &Path,
    stored: &StoredFiles,
    file: &mut File,
) -> Result<bool, AppError> {
    if file.base64.is_some() {
        return Ok(true);
    }
    let Some(record) = stored.get(&file.id) else {
        return Ok(false);
    };
    let bytes = match read_model_bytes(root, record).await {
        Ok(bytes) => bytes,
        Err(AppError::ResourceNotFound) => return Ok(false),
        Err(error) => return Err(error),
    };
    file.base64 = Some(BASE64.encode(bytes));
    // The stored record, not the request, says what these bytes are.
    file.content_type = record.content_type.clone();
    file.name = record.name.clone();
    Ok(true)
}

fn referenced_ids<'a>(files: impl Iterator<Item = &'a File>) -> Vec<Uuid> {
    files
        .filter(|file| file.base64.is_none())
        .map(|file| file.id)
        .collect()
}

pub async fn hydrate_files(
    files: &mut [File],
    user_id: Uuid,
    state: &SharedState,
) -> Result<(), AppError> {
    let ids = referenced_ids(files.iter());
    let stored = uploaded_files_for_user(&state.database, user_id, &ids).await?;
    let mut left = MAX_REQUEST_ATTACHMENT_BYTES;
    for file in files.iter() {
        reserve(&stored, file, &mut left).map_err(|_| AppError::ResourceNotFound)?;
    }
    for file in files {
        if !read_stored_file(&state.settings.file_storage_root, &stored, file).await? {
            return Err(AppError::ResourceNotFound);
        }
    }
    Ok(())
}

pub async fn hydrate_prompt_files(
    prompts: &mut [Prompt],
    user_id: Uuid,
    state: &SharedState,
) -> Result<(), AppError> {
    let ids = referenced_ids(prompts.iter().flat_map(|prompt| &prompt.files));
    let stored = uploaded_files_for_user(&state.database, user_id, &ids).await?;
    hydrate_prompts_from(
        &state.settings.file_storage_root,
        &stored,
        prompts,
        MAX_REQUEST_ATTACHMENT_BYTES,
    )
    .await
}

// Newest first, so the files of this turn are kept and the oldest ones give way. A file that
// can't be sent becomes a note: an old attachment must never stop the chat. What doesn't fit is
// dropped before anything is read, so the files in memory never exceed the limit.
async fn hydrate_prompts_from(
    root: &Path,
    stored: &StoredFiles,
    prompts: &mut [Prompt],
    mut left: u64,
) -> Result<(), AppError> {
    for prompt in prompts.iter_mut().rev() {
        for file in std::mem::take(&mut prompt.files) {
            match reserve(stored, &file, &mut left) {
                Ok(()) => prompt.files.push(file),
                Err(reason) => note_unsendable(&mut prompt.text, &file.name, reason),
            }
        }
    }
    for prompt in prompts {
        for mut file in std::mem::take(&mut prompt.files) {
            if read_stored_file(root, stored, &mut file).await? {
                prompt.files.push(file);
            } else {
                note_unsendable(&mut prompt.text, &file.name, Unsendable::Missing);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{files::FileUploadStatus, messages::ChatRole};
    use chrono::Utc;

    fn file(id: Uuid, inline: bool) -> File {
        File {
            id,
            size: None,
            name: "file.txt".into(),
            content_type: "text/plain".into(),
            openai_id: None,
            base64: inline.then(|| "YQ==".into()),
        }
    }

    fn record(id: Uuid, name: &str, content_type: &str, size: i64) -> files::Model {
        files::Model {
            id,
            user_id: Uuid::new_v4(),
            name: name.into(),
            content_type: content_type.into(),
            size,
            local_path: String::new(),
            description: None,
            url: None,
            sha256: None,
            status: FileUploadStatus::Uploaded,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            metadata: None,
        }
    }

    struct Storage {
        root: std::path::PathBuf,
        files: StoredFiles,
    }

    impl Storage {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("grengin-attach-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            Self {
                root,
                files: StoredFiles::new(),
            }
        }

        fn add(&mut self, name: &str, content_type: &str, bytes: &[u8]) -> Uuid {
            let id = Uuid::new_v4();
            let path = self.root.join(id.to_string());
            std::fs::write(&path, bytes).unwrap();
            let model = files::Model {
                local_path: path.to_string_lossy().into_owned(),
                ..record(id, name, content_type, bytes.len() as i64)
            };
            self.files.insert(id, model);
            id
        }

        async fn hydrate(&self, prompts: &mut [Prompt], left: u64) {
            hydrate_prompts_from(&self.root, &self.files, prompts, left)
                .await
                .unwrap();
        }
    }

    impl Drop for Storage {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn prompt(text: &str, files: Vec<File>) -> Prompt {
        Prompt {
            text: text.into(),
            role: ChatRole::User,
            files,
        }
    }

    #[test]
    fn every_message_is_validated_before_any_is_saved() {
        let stored = Uuid::new_v4();
        let inline = Uuid::new_v4();
        let messages = vec![
            MessageRequest {
                role: ChatRole::User,
                content: "first".into(),
                files: vec![],
            },
            MessageRequest {
                role: ChatRole::User,
                content: "second".into(),
                files: vec![file(stored, false), file(inline, true)],
            },
        ];
        assert_eq!(incoming_stored_ids(&messages, false), vec![stored]);
        assert_eq!(incoming_stored_ids(&messages, true), vec![stored, inline]);
    }

    fn message(files: Vec<File>) -> MessageRequest {
        MessageRequest {
            role: ChatRole::User,
            content: "hi".into(),
            files,
        }
    }

    #[test]
    fn repeated_file_ids_in_one_message_are_rejected() {
        let id = Uuid::new_v4();
        assert!(matches!(
            ensure_attachment_counts(&[message(vec![file(id, false), file(id, false)])]),
            Err(AppError::ValidationInvalidField { field: "files" })
        ));
        assert!(ensure_attachment_counts(&[message(vec![file(id, false)])]).is_ok());
    }

    #[test]
    fn attachment_count_is_capped_across_the_request() {
        let files = |n: usize| (0..n).map(|_| file(Uuid::new_v4(), false)).collect();
        assert!(ensure_attachment_counts(&[message(files(MAX_ATTACHMENTS_PER_REQUEST))]).is_ok());
        assert!(
            ensure_attachment_counts(&[
                message(files(MAX_ATTACHMENTS_PER_REQUEST)),
                message(files(1))
            ])
            .is_err()
        );
    }

    #[tokio::test]
    async fn a_deleted_file_becomes_a_note_and_the_chat_goes_on() {
        let mut storage = Storage::new();
        let kept = storage.add("kept.txt", "text/plain", b"kept");
        let lost_bytes = storage.add("lost.txt", "text/plain", b"lost");
        std::fs::remove_file(&storage.files[&lost_bytes].local_path).unwrap();
        let mut prompts = vec![
            prompt("", vec![file(Uuid::new_v4(), false)]),
            prompt("look", vec![file(lost_bytes, false), file(kept, false)]),
        ];
        storage.hydrate(&mut prompts, 100).await;
        assert!(prompts[0].files.is_empty());
        assert_eq!(
            prompts[0].text,
            "[The attachment \"file.txt\" is no longer available.]"
        );
        assert_eq!(prompts[1].files.len(), 1);
        assert_eq!(prompts[1].files[0].base64.as_deref(), Some("a2VwdA=="));
        assert!(prompts[1].text.starts_with("look\n\n[The attachment"));
    }

    #[tokio::test]
    async fn the_oldest_attachments_give_way_when_the_chat_is_too_large() {
        let mut storage = Storage::new();
        let id = storage.add("same.txt", "text/plain", &[b'a'; 10]);
        let mut prompts = (0..3)
            .map(|_| prompt("", vec![file(id, false)]))
            .collect::<Vec<_>>();
        storage.hydrate(&mut prompts, 25).await;
        assert!(
            prompts[0].files.is_empty() && prompts[0].text.contains("left out"),
            "every use of the file counts, and the oldest one is dropped"
        );
        assert_eq!((prompts[1].files.len(), prompts[2].files.len()), (1, 1));

        let mut inline = vec![prompt("", vec![file(Uuid::new_v4(), true)])];
        storage.hydrate(&mut inline, 2).await;
        assert!(
            inline[0].files.is_empty(),
            "inline files in the history count too"
        );
    }

    #[tokio::test]
    async fn hydration_preserves_inline_inputs_and_uses_stored_bytes_for_references() {
        let mut storage = Storage::new();
        let id = storage.add("stored.md", "text/markdown", b"stored");
        let mut prompts = vec![prompt(
            "",
            vec![file(id, false), file(Uuid::new_v4(), true)],
        )];
        storage.hydrate(&mut prompts, 100).await;
        let files = &prompts[0].files;
        assert_eq!(files[0].base64.as_deref(), Some("c3RvcmVk"));
        assert_eq!(
            (files[0].name.as_str(), files[0].content_type.as_str()),
            ("stored.md", "text/markdown"),
            "a stored file is described by its record, not by the request"
        );
        assert_eq!(files[1].base64.as_deref(), Some("YQ=="));
        assert_eq!(files[1].name, "file.txt");
    }

    #[test]
    fn a_file_attached_to_many_messages_counts_every_time() {
        let policy = AttachmentSettings {
            accepted_types: vec![".txt".into()],
            max_file_bytes: 25 * 1024 * 1024,
            max_files_per_message: 1,
        };
        let id = Uuid::new_v4();
        let stored =
            StoredFiles::from([(id, record(id, "big.txt", "text/plain", 25 * 1024 * 1024))]);
        let send = |times: usize| {
            (0..times)
                .map(|_| message(vec![file(id, false)]))
                .collect::<Vec<_>>()
        };
        assert!(attachments_accepted(&policy, &send(8), false, &stored).unwrap());
        assert!(!attachments_accepted(&policy, &send(9), false, &stored).unwrap());
    }

    #[test]
    fn a_file_that_does_not_belong_to_the_user_is_not_found() {
        let policy = AttachmentSettings {
            accepted_types: vec!["*/*".into()],
            max_file_bytes: 10,
            max_files_per_message: 1,
        };
        let request = [message(vec![file(Uuid::new_v4(), false)])];
        assert!(matches!(
            attachments_accepted(&policy, &request, false, &StoredFiles::new()),
            Err(AppError::ResourceNotFound)
        ));
    }

    #[test]
    fn accepted_types_match_by_mime_wildcard_and_extension() {
        let accepted = ["image/*", "application/pdf", ".tar.gz", ".txt"]
            .map(String::from)
            .to_vec();
        assert!(accepts_type(&accepted, "image/PNG", "a.png"));
        assert!(accepts_type(
            &accepted,
            "application/pdf; charset=binary",
            "report"
        ));
        assert!(accepts_type(
            &accepted,
            "application/octet-stream",
            "Backup.TAR.GZ"
        ));
        assert!(accepts_type(
            &accepted,
            "application/octet-stream",
            "notes.txt"
        ));
        assert!(!accepts_type(&accepted, "application/octet-stream", ".txt"));
        assert!(!accepts_type(&accepted, "application/zip", "archive.zip"));
        assert!(!accepts_type(&accepted, "imagex/png", "a.bin"));
        assert!(accepts_type(&["*/*".to_string()], "", "anything"));
    }

    #[test]
    fn inline_size_estimates_decoded_bytes_with_or_without_a_data_url_prefix() {
        assert_eq!(inline_size("aGVsbG8gd29ybGQ="), 11);
        assert_eq!(inline_size("data:text/plain;base64,aGVsbG8gd29ybGQ="), 11);
        assert_eq!(inline_size("aGVs\nbG8="), 5);
        assert_eq!(
            inline_size("aGVsbG8gd29ybGQ=,YQ=="),
            u64::MAX,
            "a comma inside a plain payload must not hide the bytes before it"
        );
    }

    #[test]
    fn global_attachments_publish_the_configured_limits_in_snake_case() {
        let settings = AttachmentSettings {
            accepted_types: vec!["image/*".into(), ".pdf".into()],
            max_file_bytes: 1024,
            max_files_per_message: 3,
        };
        assert_eq!(
            serde_json::to_value(global_attachments(&settings)).unwrap(),
            serde_json::json!({
                "accepted_types": ["image/*", ".pdf"],
                "max_file_size_bytes": 1024,
                "max_files_per_message": 3
            })
        );
    }

    #[test]
    fn inline_headers_padding_and_whitespace_cannot_hide_large_inputs() {
        for value in [
            format!("data:{};base64,YQ==", "a".repeat(257)),
            "YQ===".into(),
            "YQ==YQ==".into(),
            "a".into(),
        ] {
            assert_eq!(inline_size(&value), u64::MAX);
        }
        assert_eq!(inline_size("YQ"), 1);
        assert_eq!(inline_size("YWI="), 2);
        assert_eq!(inline_size("Y W\nI="), 2);
    }

    #[test]
    fn whitespace_cannot_hide_bytes_but_mime_line_breaks_are_accepted() {
        let policy = AttachmentSettings {
            accepted_types: vec![".txt".into()],
            max_file_bytes: 3 * 1024,
            max_files_per_message: 1,
        };
        let inline = |data: String| {
            vec![message(vec![File {
                base64: Some(data),
                ..file(Uuid::new_v4(), true)
            }])]
        };
        let full = "QUFB".repeat(1024);
        let wrapped = full
            .as_bytes()
            .chunks(76)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect::<Vec<_>>()
            .join("\r\n");
        let none = StoredFiles::new();
        assert!(attachments_accepted(&policy, &inline(wrapped), false, &none).unwrap());
        let padded = format!("YQ{}==", " ".repeat(64 * 1024));
        assert_eq!(inline_size(&padded), 1, "the bytes it decodes to are tiny");
        assert!(
            !attachments_accepted(&policy, &inline(padded), false, &none).unwrap(),
            "but the text sent is far larger than any allowed file"
        );
    }

    #[test]
    fn image_generation_persists_only_canonical_stored_references() {
        let id = Uuid::new_v4();
        let mut request = vec![message(vec![File {
            name: "wrong.exe".into(),
            content_type: "bad/type".into(),
            openai_id: Some("untrusted".into()),
            ..file(id, true)
        }])];
        let stored = StoredFiles::from([(id, record(id, "ok.png", "image/png", 2))]);
        canonicalize_stored_files(&mut request, &stored).unwrap();
        let file = &request[0].files[0];
        assert!(file.base64.is_none() && file.openai_id.is_none());
        assert_eq!(
            (file.name.as_str(), file.content_type.as_str(), file.size),
            ("ok.png", "image/png", Some(2))
        );
    }

    #[test]
    fn every_message_in_the_request_and_every_stored_file_is_held_to_the_limits() {
        let policy = AttachmentSettings {
            accepted_types: vec!["image/*".into(), ".txt".into()],
            max_file_bytes: 10,
            max_files_per_message: 1,
        };
        let large_inline = File {
            base64: Some("YWFhYWFhYWFhYWFhYWFhYWFh".into()),
            ..file(Uuid::new_v4(), true)
        };
        let small_inline = file(Uuid::new_v4(), true);
        let send = |first: Vec<File>, last: Vec<File>| {
            vec![
                MessageRequest {
                    role: ChatRole::User,
                    content: "first".into(),
                    files: first,
                },
                MessageRequest {
                    role: ChatRole::User,
                    content: "last".into(),
                    files: last,
                },
            ]
        };
        let accepted = |messages: &[MessageRequest], image_generation, stored: &StoredFiles| {
            attachments_accepted(&policy, messages, image_generation, stored).unwrap()
        };
        let none = StoredFiles::new();
        assert!(accepted(
            &send(vec![], vec![small_inline.clone()]),
            false,
            &none
        ));
        assert!(
            !accepted(&send(vec![large_inline], vec![]), false, &none),
            "a file on an earlier message of the same request is sent too"
        );
        assert!(!accepted(
            &send(vec![small_inline.clone(), small_inline.clone()], vec![]),
            false,
            &none
        ));
        let id = small_inline.id;
        let stored = |size: i64, content_type: &str| {
            StoredFiles::from([(id, record(id, "x.bin", content_type, size))])
        };
        let messages = send(vec![], vec![small_inline]);
        assert!(
            !accepted(&messages, true, &stored(1_000, "image/png")),
            "image generation is judged by the stored file it reads, not the inline bytes"
        );
        assert!(!accepted(&messages, true, &stored(5, "application/zip")));
        assert!(accepted(&messages, true, &stored(5, "image/png")));
    }
}
