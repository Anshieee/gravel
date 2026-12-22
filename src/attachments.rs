//! Browser-form parsing for composer prompts, text files, and binary images.
//!
//! The server integration owns the routes and enables Axum's `multipart`
//! feature. This module only parses an already-received request: it never
//! reads from or writes to the filesystem, and attachment filenames are kept
//! only as sanitized display labels, never as paths.

use axum::{
    extract::{Form, FromRequest, Multipart, Request, multipart::Field},
    http::header::CONTENT_TYPE,
};
use serde::Deserialize;

use crate::composer_image::{self, ComposerImage, MAX_IMAGE_BYTES, MAX_IMAGE_FILES, MAX_IMAGE_TOTAL_BYTES};
use crate::server::ApiError;

/// Maximum number of text attachments accepted from one composer form.
pub(crate) const MAX_ATTACHMENTS: usize = 10;
/// Maximum size of one text attachment, in bytes.
pub(crate) const MAX_ATTACHMENT_BYTES: usize = 32 * 1024;
/// Maximum combined size of all text attachments, in bytes.
pub(crate) const MAX_ATTACHMENT_TOTAL_BYTES: usize = 48 * 1024;
/// Maximum counted form-text bytes in one submission.
///
/// Counted bytes are the prompt, attachment contents, and any other text
/// fields. Multipart boundaries and headers are not counted here; the
/// router's body limit remains the backstop for raw request size.
pub(crate) const MAX_FORM_TEXT_BYTES: usize = 60_000;
/// Maximum size of the rendered provider prompt, in bytes.
///
/// This mirrors `MAX_PROMPT` in `server.rs`, whose `validate_prompt` limit
/// is applied again by `App::send`. Keep the two values in sync.
pub(crate) const MAX_PROVIDER_PROMPT_BYTES: usize = 60_000;
/// Maximum number of unrecognised text fields retained for form metadata.
pub(crate) const MAX_EXTRA_FIELDS: usize = 16;
/// Maximum size of one unrecognised text field, in bytes.
pub(crate) const MAX_EXTRA_FIELD_BYTES: usize = 4 * 1024;
/// Maximum size of a multipart field name, in bytes.
pub(crate) const MAX_FIELD_NAME_BYTES: usize = 128;
/// Maximum size of a sanitized attachment filename, in bytes.
pub(crate) const MAX_FILENAME_BYTES: usize = 128;
/// Human-readable description of the attachment kinds that are supported.
pub(crate) const SUPPORTED_ATTACHMENT_DESCRIPTION: &str = "UTF-8 text files";

/// A composer submission parsed from a browser form.
///
/// For the send route, call [`ComposerInput::render_text`] and pass its
/// result to the existing send path. For a draft route, keep this value as
/// editable state: `prompt`, `attachments`, and `extra_fields` preserve the
/// submitted text and attachment contents without rendering a provider
/// prompt. An empty `prompt` with no attachments is a valid parsed input
/// (for example, clearing a draft); `render_text` rejects it for sending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ComposerInput {
    /// The submitted `prompt` text, exactly as sent.
    pub(crate) prompt: String,
    /// Accepted UTF-8 text attachments, in submission order.
    pub(crate) attachments: Vec<TextAttachment>,
    pub(crate) images: Vec<ComposerImage>,
    /// Other small text fields from a multipart form, in submission order.
    ///
    /// The urlencoded form does not collect extra fields; only `prompt` is
    /// read there, preserving the pre-existing behaviour.
    pub(crate) extra_fields: Vec<(String, String)>,
}

/// One accepted UTF-8 text attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextAttachment {
    /// Sanitized filename label. This is never a filesystem path and must
    /// not be used as one.
    pub(crate) filename: String,
    /// Declared content-type essence (for example `text/plain`), with any
    /// parameters such as `charset` removed.
    pub(crate) content_type: Option<String>,
    /// Attachment contents decoded as UTF-8 text.
    pub(crate) text: String,
}

impl ComposerInput {
    /// Render this input as the prompt sent to a provider.
    ///
    /// A prompt-only submission renders as the trimmed prompt, matching the
    /// existing send behaviour. When attachments are present they are
    /// appended after the prompt (or alone, for attachment-only input),
    /// each inside clearly delimited markers naming the sanitized file.
    pub(crate) fn render_text(&self) -> Result<String, ApiError> {
        if self.prompt.contains('\0')
            || self
                .attachments
                .iter()
                .any(|attachment| attachment.text.contains('\0'))
        {
            return Err(ApiError::bad(
                "Prompt and attachments must not contain NUL bytes",
            ));
        }
        let rendered = render_prompt(&self.prompt, &self.attachments);
        let rendered = rendered.trim_end();
        if rendered.is_empty() && self.images.is_empty() {
            return Err(ApiError::bad("Enter a prompt or attach a file"));
        }
        if rendered.len() > MAX_PROVIDER_PROMPT_BYTES {
            return Err(ApiError::bad(format!(
                "Prompt with attachments is too large: {} bytes; limit is {MAX_PROVIDER_PROMPT_BYTES} bytes",
                rendered.len()
            )));
        }
        Ok(rendered.to_owned())
    }
}

/// Parse a composer submission from a browser-form request.
///
/// `application/x-www-form-urlencoded` requests keep the existing behaviour:
/// the `prompt` field is read and no attachments are present.
/// `multipart/form-data` requests read the same `prompt` text field plus
/// file fields as UTF-8 text attachments or bounded PNG/JPEG images (the
/// native form should name its file input `attachments`).
///
/// Errors are reported as `ApiError::bad` (400) with a message suitable for
/// showing to the user. Attachment contents are bounded while they are
/// read, not after they have been collected.
pub(crate) async fn prompt_from_request(
    request: axum::extract::Request,
) -> Result<ComposerInput, ApiError> {
    let content_type = content_type_essence(
        request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
    );
    match content_type.as_deref() {
        Some("multipart/form-data") => prompt_from_multipart(request).await,
        Some("application/x-www-form-urlencoded") => prompt_from_urlencoded(request).await,
        _ => Err(ApiError::bad(
            "Expected a browser form submission (urlencoded or multipart)",
        )),
    }
}

async fn prompt_from_urlencoded(request: Request) -> Result<ComposerInput, ApiError> {
    #[derive(Deserialize)]
    struct UrlEncodedPromptForm {
        #[serde(default)]
        prompt: Option<String>,
    }

    let Form(form) = Form::<UrlEncodedPromptForm>::from_request(request, &())
        .await
        .map_err(|error| {
            ApiError::bad(format!("Invalid form submission: {}", error.body_text()))
        })?;
    let prompt = form.prompt.unwrap_or_default();
    if prompt.len() > MAX_FORM_TEXT_BYTES {
        return Err(ApiError::bad(format!(
            "Prompt is too large: {} bytes; limit is {MAX_FORM_TEXT_BYTES} bytes",
            prompt.len()
        )));
    }
    if prompt.contains('\0') {
        return Err(ApiError::bad("Prompt must not contain NUL bytes"));
    }
    Ok(ComposerInput {
        prompt,
        attachments: Vec::new(),
        images: Vec::new(),
        extra_fields: Vec::new(),
    })
}

async fn prompt_from_multipart(request: Request) -> Result<ComposerInput, ApiError> {
    let mut multipart = Multipart::from_request(request, &())
        .await
        .map_err(|error| {
            ApiError::bad(format!(
                "Invalid multipart form submission: {}",
                error.body_text()
            ))
        })?;

    let mut prompt: Option<String> = None;
    let mut attachments: Vec<TextAttachment> = Vec::new();
    let mut images = Vec::new();
    let mut image_bytes = 0;
    let mut extra_fields: Vec<(String, String)> = Vec::new();
    let mut counted_bytes: usize = 0;
    let mut attachment_bytes: usize = 0;

    while let Some(field) = multipart.next_field().await.map_err(|error| {
        ApiError::bad(format!(
            "Invalid multipart form submission: {}",
            error.body_text()
        ))
    })? {
        let name = field.name().unwrap_or_default().to_owned();
        let raw_file_name = field.file_name().map(ToOwned::to_owned);
        let declared_content_type = content_type_essence(field.content_type());

        if name.trim().is_empty() {
            return Err(ApiError::bad("Multipart form field is missing a name"));
        }
        if name.len() > MAX_FIELD_NAME_BYTES {
            return Err(ApiError::bad("Multipart form field name is too long"));
        }
        let name = name.trim().to_owned();

        // Browsers send an empty part for a file input with no file chosen.
        // That placeholder is not an attachment and is not an error.
        if raw_file_name
            .as_deref()
            .is_some_and(|file_name| file_name.trim().is_empty())
        {
            drain_empty_file_field(field).await?;
            continue;
        }

        if name == "prompt" && raw_file_name.is_none() {
            if prompt.is_some() {
                return Err(ApiError::bad("Prompt field was sent more than once"));
            }
            let limit = MAX_FORM_TEXT_BYTES.saturating_sub(counted_bytes);
            let bytes = read_field_bounded(
                field,
                limit,
                &format!(
                    "Prompt is too large; prompt and attachments together may contain at most {MAX_FORM_TEXT_BYTES} bytes"
                ),
            )
            .await?;
            counted_bytes = counted_bytes
                .checked_add(bytes.len())
                .ok_or_else(|| ApiError::bad("Form submission is too large"))?;
            let text = decode_text_field(bytes, "Prompt")?;
            if text.contains('\0') {
                return Err(ApiError::bad("Prompt must not contain NUL bytes"));
            }
            prompt = Some(text);
            continue;
        }

        if let Some(raw_file_name) = raw_file_name {
            let filename = sanitize_filename(&raw_file_name);
            if declared_content_type.as_deref().is_some_and(is_image_content_type)
                || has_image_extension(&filename)
            {
                if images.len() >= MAX_IMAGE_FILES {
                    return Err(ApiError::bad(format!("Attach at most {MAX_IMAGE_FILES} images")));
                }
                let bytes = read_field_bounded(
                    field,
                    MAX_IMAGE_BYTES.min(MAX_IMAGE_TOTAL_BYTES.saturating_sub(image_bytes)),
                    "Images are limited to 1 MiB each and 1.5 MiB combined",
                ).await?;
                let mime = composer_image::image_mime(&bytes)
                    .map_err(|error| ApiError::bad(format!("Image `{filename}`: {error}")))?;
                // Decode once before enqueueing, so malformed or oversized image
                // headers cannot be stored or sent to a provider.
                let bytes = tokio::task::spawn_blocking(move || {
                    composer_image::decode(&bytes)?;
                    Ok::<_, anyhow::Error>(bytes)
                }).await.map_err(|_| ApiError::bad("Could not validate image"))?
                    .map_err(|error| ApiError::bad(format!("Image `{filename}`: {error}")))?;
                image_bytes += bytes.len();
                images.push(ComposerImage { filename, mime, bytes });
                continue;
            }
            if attachments.len() >= MAX_ATTACHMENTS {
                return Err(ApiError::bad(format!(
                    "Attach at most {MAX_ATTACHMENTS} text files"
                )));
            }
            let per_file_limit = MAX_ATTACHMENT_BYTES;
            let cumulative_limit = MAX_ATTACHMENT_TOTAL_BYTES.saturating_sub(attachment_bytes);
            let form_limit = MAX_FORM_TEXT_BYTES.saturating_sub(counted_bytes);
            let limit = per_file_limit.min(cumulative_limit).min(form_limit);
            let too_large_message = if limit == cumulative_limit
                && cumulative_limit < per_file_limit
            {
                format!(
                    "Attachments together are too large; attachments may contain at most {MAX_ATTACHMENT_TOTAL_BYTES} bytes in total"
                )
            } else if limit == form_limit && form_limit < per_file_limit {
                format!(
                    "Prompt and attachments together are too large; they may contain at most {MAX_FORM_TEXT_BYTES} bytes in total"
                )
            } else {
                format!(
                    "Attachment `{filename}` is too large; one attachment may contain at most {MAX_ATTACHMENT_BYTES} bytes"
                )
            };
            let bytes = read_field_bounded(field, limit, &too_large_message).await?;
            if bytes.is_empty() {
                continue;
            }
            validate_attachment_kind(&filename, declared_content_type.as_deref())?;
            let text = String::from_utf8(bytes).map_err(|_| {
                ApiError::bad(format!(
                    "Attachment `{filename}` is not valid UTF-8 text. Attach a {SUPPORTED_ATTACHMENT_DESCRIPTION} file instead"
                ))
            })?;
            if contains_disallowed_control(&text) {
                return Err(ApiError::bad(format!(
                    "Attachment `{filename}` appears to be binary data, not text. Attach a {SUPPORTED_ATTACHMENT_DESCRIPTION} file instead"
                )));
            }
            let byte_len = text.len();
            attachment_bytes = attachment_bytes
                .checked_add(byte_len)
                .ok_or_else(|| ApiError::bad("Attachments together are too large"))?;
            counted_bytes = counted_bytes
                .checked_add(byte_len)
                .ok_or_else(|| ApiError::bad("Form submission is too large"))?;
            attachments.push(TextAttachment {
                filename,
                content_type: declared_content_type,
                text,
            });
            continue;
        }

        // Any other text field is retained as bounded form metadata so that
        // the caller can decide whether to use it.
        if extra_fields.len() >= MAX_EXTRA_FIELDS {
            return Err(ApiError::bad("Form submission has too many fields"));
        }
        let form_limit = MAX_FORM_TEXT_BYTES.saturating_sub(counted_bytes);
        let limit = MAX_EXTRA_FIELD_BYTES.min(form_limit);
        let too_large_message = if form_limit < MAX_EXTRA_FIELD_BYTES {
            format!(
                "Prompt and attachments together are too large; they may contain at most {MAX_FORM_TEXT_BYTES} bytes in total"
            )
        } else {
            format!(
                "Form field `{name}` is too large; one field may contain at most {MAX_EXTRA_FIELD_BYTES} bytes"
            )
        };
        let bytes = read_field_bounded(field, limit, &too_large_message).await?;
        counted_bytes = counted_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| ApiError::bad("Form submission is too large"))?;
        let text = decode_text_field(bytes, &format!("Form field `{name}`"))?;
        if text.contains('\0') {
            return Err(ApiError::bad(format!(
                "Form field `{name}` must not contain NUL bytes"
            )));
        }
        extra_fields.push((name, text));
    }

    Ok(ComposerInput {
        prompt: prompt.unwrap_or_default(),
        attachments,
        images,
        extra_fields,
    })
}

/// Read one multipart field, rejecting it as soon as it exceeds `limit`.
async fn read_field_bounded(
    mut field: Field<'_>,
    limit: usize,
    too_large_message: &str,
) -> Result<Vec<u8>, ApiError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|error| {
        ApiError::bad(format!(
            "Invalid multipart form submission: {}",
            error.body_text()
        ))
    })? {
        if chunk.len() > limit - bytes.len() {
            return Err(ApiError::bad(too_large_message.to_owned()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Consume the placeholder part sent for a file input with no file chosen.
async fn drain_empty_file_field(mut field: Field<'_>) -> Result<(), ApiError> {
    while let Some(chunk) = field.chunk().await.map_err(|error| {
        ApiError::bad(format!(
            "Invalid multipart form submission: {}",
            error.body_text()
        ))
    })? {
        if !chunk.is_empty() {
            return Err(ApiError::bad("An attachment was sent without a filename"));
        }
    }
    Ok(())
}

fn decode_text_field(bytes: Vec<u8>, label: &str) -> Result<String, ApiError> {
    String::from_utf8(bytes).map_err(|_| ApiError::bad(format!("{label} must be UTF-8 text")))
}

/// Reduce a client-supplied filename to a single safe display label.
///
/// Directory components are dropped, control characters are replaced, and
/// the result is truncated on a character boundary. The result is only a
/// label for prompts and drafts; it is never used as a filesystem path.
fn sanitize_filename(raw: &str) -> String {
    let component = raw
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .last()
        .unwrap_or_default();
    let mut cleaned = String::with_capacity(component.len());
    for character in component.chars() {
        cleaned.push(if character.is_control() {
            '_'
        } else {
            character
        });
    }
    let mut cleaned = cleaned.trim().to_owned();
    while cleaned.ends_with('.') || cleaned.ends_with(' ') {
        cleaned.pop();
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "attachment".to_owned();
    }
    while cleaned.len() > MAX_FILENAME_BYTES {
        cleaned.pop();
    }
    while cleaned.ends_with('.') || cleaned.ends_with(' ') {
        cleaned.pop();
    }
    if cleaned.is_empty() {
        return "attachment".to_owned();
    }
    cleaned
}

fn content_type_essence(raw: Option<&str>) -> Option<String> {
    let essence = raw?.split(';').next()?.trim().to_ascii_lowercase();
    (!essence.is_empty()).then_some(essence)
}

fn is_image_content_type(essence: &str) -> bool {
    essence.starts_with("image/")
}

fn is_text_like_content_type(essence: &str) -> bool {
    essence.starts_with("text/")
        || essence.ends_with("+json")
        || essence.ends_with("+xml")
        || matches!(
            essence,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-toml"
        )
}

fn extension(filename: &str) -> Option<String> {
    let suffix = filename.rsplit('.').next()?;
    if suffix.is_empty() || suffix.len() == filename.len() {
        return None;
    }
    Some(suffix.to_ascii_lowercase())
}

fn has_text_extension(filename: &str) -> bool {
    if filename.eq_ignore_ascii_case("dockerfile")
        || filename.eq_ignore_ascii_case("makefile")
        || filename.eq_ignore_ascii_case("license")
        || filename.eq_ignore_ascii_case("readme")
    {
        return true;
    }
    matches!(
        extension(filename).as_deref(),
        Some(
            "txt"
                | "text"
                | "md"
                | "markdown"
                | "rs"
                | "py"
                | "rb"
                | "php"
                | "js"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "jsx"
                | "json"
                | "jsonl"
                | "toml"
                | "yaml"
                | "yml"
                | "csv"
                | "tsv"
                | "html"
                | "htm"
                | "css"
                | "scss"
                | "less"
                | "xml"
                | "svg"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "cxx"
                | "hpp"
                | "java"
                | "go"
                | "kt"
                | "kts"
                | "scala"
                | "swift"
                | "dart"
                | "lua"
                | "pl"
                | "r"
                | "jl"
                | "sql"
                | "ini"
                | "cfg"
                | "conf"
                | "log"
                | "env"
                | "lock"
        )
    )
}

fn has_image_extension(filename: &str) -> bool {
    matches!(
        extension(filename).as_deref(),
        Some(
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "ico"
                | "cur"
                | "tif"
                | "tiff"
                | "avif"
                | "heic"
                | "heif"
                | "jxl"
        )
    )
}

fn validate_attachment_kind(
    filename: &str,
    declared_content_type: Option<&str>,
) -> Result<(), ApiError> {
    if declared_content_type.is_some_and(is_image_content_type) || has_image_extension(filename) {
        return Err(ApiError::bad("Only PNG and JPEG images are supported"));
    }
    let Some(declared) = declared_content_type else {
        return Ok(());
    };
    if is_text_like_content_type(declared) || has_text_extension(filename) {
        return Ok(());
    }
    if declared == "application/octet-stream" && extension(filename).is_none() {
        return Ok(());
    }
    Err(ApiError::bad(format!(
        "Attachment `{filename}` is not a supported text file. Attach a {SUPPORTED_ATTACHMENT_DESCRIPTION} file instead"
    )))
}

fn contains_disallowed_control(text: &str) -> bool {
    text.chars().any(|character| {
        character.is_control() && !matches!(character, '\t' | '\n' | '\r' | '\u{000C}')
    })
}

fn render_prompt(prompt: &str, attachments: &[TextAttachment]) -> String {
    let prompt = prompt.trim();
    if attachments.is_empty() {
        return prompt.to_owned();
    }
    let mut rendered = String::new();
    if prompt.is_empty() {
        rendered.push_str("Attached text file(s) follow.\n");
    } else {
        rendered.push_str(prompt);
        rendered.push_str("\n\n");
    }
    let total = attachments.len();
    for (index, attachment) in attachments.iter().enumerate() {
        let filename = sanitize_filename(&attachment.filename);
        rendered.push_str(&format!(
            "--- attached text file {} of {total}: {filename} ---\n",
            index + 1
        ));
        rendered.push_str(&attachment.text);
        if !attachment.text.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str(&format!(
            "--- end attached text file {} of {total}: {filename} ---\n",
            index + 1
        ));
    }
    rendered
}

#[cfg(test)]
mod tests {
    use axum::body::Body;

    use super::*;

    const BOUNDARY: &str = "workbench-test-boundary";

    fn urlencoded_request(body: &str) -> Request {
        Request::builder()
            .method("POST")
            .uri("/thread/1/send")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    fn multipart_request(parts: Vec<Vec<u8>>) -> Request {
        Request::builder()
            .method("POST")
            .uri("/thread/1/send")
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(multipart_body(&parts)))
            .unwrap()
    }

    fn multipart_body(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for part in parts {
            body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
            body.extend_from_slice(part);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        body
    }

    fn text_part(name: &str, value: &str) -> Vec<u8> {
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}").into_bytes()
    }

    fn file_part(name: &str, filename: &str, content_type: &str, content: &[u8]) -> Vec<u8> {
        let mut part = format!(
            "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .into_bytes();
        part.extend_from_slice(content);
        part
    }

    #[tokio::test]
    async fn urlencoded_prompt_is_preserved() {
        let input = prompt_from_request(urlencoded_request("prompt=hello+world%21"))
            .await
            .unwrap();
        assert_eq!(input.prompt, "hello world!");
        assert!(input.attachments.is_empty());
        assert_eq!(input.render_text().unwrap(), "hello world!");
    }

    #[tokio::test]
    async fn urlencoded_missing_prompt_parses_but_does_not_send() {
        let input = prompt_from_request(urlencoded_request("other=1"))
            .await
            .unwrap();
        assert_eq!(input.prompt, "");
        let error = input.render_text().unwrap_err();
        assert!(error.message().contains("Enter a prompt"));
    }

    #[tokio::test]
    async fn multipart_prompt_and_text_attachment() {
        let input = prompt_from_request(multipart_request(vec![
            text_part("prompt", "Summarize this"),
            file_part(
                "attachments",
                "notes.txt",
                "text/plain",
                b"line one\nline two",
            ),
        ]))
        .await
        .unwrap();
        assert_eq!(input.prompt, "Summarize this");
        assert_eq!(input.attachments.len(), 1);
        assert_eq!(input.attachments[0].filename, "notes.txt");
        assert_eq!(
            input.attachments[0].content_type.as_deref(),
            Some("text/plain")
        );
        assert_eq!(input.attachments[0].text, "line one\nline two");
        let rendered = input.render_text().unwrap();
        assert!(rendered.starts_with("Summarize this\n\n"));
        assert!(rendered.contains("--- attached text file 1 of 1: notes.txt ---\n"));
        assert!(rendered.contains("line one\nline two\n"));
        assert!(rendered.contains("--- end attached text file 1 of 1: notes.txt ---"));
    }

    #[tokio::test]
    async fn multipart_attachment_only_input() {
        let input = prompt_from_request(multipart_request(vec![file_part(
            "attachments",
            "log.txt",
            "text/plain; charset=utf-8",
            b"only attachment",
        )]))
        .await
        .unwrap();
        assert_eq!(input.prompt, "");
        assert_eq!(
            input.attachments[0].content_type.as_deref(),
            Some("text/plain")
        );
        let rendered = input.render_text().unwrap();
        assert!(rendered.starts_with("Attached text file(s) follow.\n"));
        assert!(rendered.contains("only attachment"));
    }

    #[tokio::test]
    async fn multipart_empty_file_selection_is_ignored() {
        let input = prompt_from_request(multipart_request(vec![
            text_part("prompt", "hello"),
            file_part("attachments", "", "application/octet-stream", b""),
        ]))
        .await
        .unwrap();
        assert_eq!(input.prompt, "hello");
        assert!(input.attachments.is_empty());
    }

    #[tokio::test]
    async fn multipart_extra_text_fields_are_metadata() {
        let input = prompt_from_request(multipart_request(vec![
            text_part("prompt", "hello"),
            text_part("source", "paste"),
        ]))
        .await
        .unwrap();
        assert_eq!(
            input.extra_fields,
            vec![("source".to_owned(), "paste".to_owned())]
        );
    }

    #[tokio::test]
    async fn multipart_keeps_image_bytes_out_of_prompt() {
        use image::{ImageEncoder, codecs::png::PngEncoder};
        let mut png = Vec::new();
        PngEncoder::new(&mut png).write_image(&[3, 7, 11], 1, 1, image::ExtendedColorType::Rgb8).unwrap();
        let input = prompt_from_request(multipart_request(vec![
            text_part("prompt", "Check this"),
            file_part("attachments", "capture.png", "application/octet-stream", &png),
        ])).await.unwrap();
        assert_eq!(input.render_text().unwrap(), "Check this");
        assert!(input.attachments.is_empty());
        assert_eq!(input.images.len(), 1);
        assert_eq!(input.images[0].mime, "image/png");
        assert_eq!(input.images[0].bytes, png);
    }

    #[tokio::test]
    async fn multipart_rejects_oversize_image() {
        let error = prompt_from_request(multipart_request(vec![file_part(
            "attachments", "too-big.png", "image/png", &vec![0; MAX_IMAGE_BYTES + 1],
        )])).await.unwrap_err();
        assert!(error.message().contains("1 MiB each"));
    }

    #[tokio::test]
    async fn multipart_rejects_malformed_image() {
        let error = prompt_from_request(multipart_request(vec![file_part(
            "attachments",
            "screenshot.png",
            "image/png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A],
        )]))
        .await
        .unwrap_err();
        assert_eq!(error.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(
            error
                .message()
                .contains("Only PNG and JPEG images")
        );
    }

    #[tokio::test]
    async fn multipart_rejects_non_utf8_attachment() {
        let error = prompt_from_request(multipart_request(vec![file_part(
            "attachments",
            "notes.txt",
            "text/plain",
            &[0xFF, 0xFE, 0x00],
        )]))
        .await
        .unwrap_err();
        assert!(error.message().contains("not valid UTF-8"));
    }

    #[tokio::test]
    async fn multipart_rejects_binary_attachment() {
        let error = prompt_from_request(multipart_request(vec![file_part(
            "attachments",
            "report.pdf",
            "application/pdf",
            b"%PDF-1.7 not text",
        )]))
        .await
        .unwrap_err();
        assert!(error.message().contains("not a supported text file"));
    }

    #[tokio::test]
    async fn multipart_rejects_too_many_attachments() {
        let mut parts = vec![text_part("prompt", "hello")];
        for index in 0..=MAX_ATTACHMENTS {
            parts.push(file_part(
                "attachments",
                &format!("file-{index}.txt"),
                "text/plain",
                b"x",
            ));
        }
        let error = prompt_from_request(multipart_request(parts))
            .await
            .unwrap_err();
        assert!(error.message().contains("at most 10"));
    }

    #[tokio::test]
    async fn multipart_rejects_oversized_attachment() {
        let error = prompt_from_request(multipart_request(vec![file_part(
            "attachments",
            "big.txt",
            "text/plain",
            &vec![b'x'; MAX_ATTACHMENT_BYTES + 1],
        )]))
        .await
        .unwrap_err();
        assert!(error.message().contains("too large"));
    }

    #[tokio::test]
    async fn multipart_sanitizes_attachment_path() {
        let input = prompt_from_request(multipart_request(vec![file_part(
            "attachments",
            "../../secret/notes.txt",
            "text/plain",
            b"contents",
        )]))
        .await
        .unwrap();
        assert_eq!(input.attachments[0].filename, "notes.txt");
        let rendered = input.render_text().unwrap();
        assert!(!rendered.contains("secret"));
    }

    #[tokio::test]
    async fn multipart_rejects_duplicate_prompt_field() {
        let error = prompt_from_request(multipart_request(vec![
            text_part("prompt", "one"),
            text_part("prompt", "two"),
        ]))
        .await
        .unwrap_err();
        assert!(error.message().contains("more than once"));
    }

    #[tokio::test]
    async fn unsupported_content_type_is_rejected() {
        let request = Request::builder()
            .method("POST")
            .uri("/thread/1/send")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let error = prompt_from_request(request).await.unwrap_err();
        assert!(error.message().contains("browser form"));
    }

    #[test]
    fn filename_sanitization_cases() {
        assert_eq!(sanitize_filename("../../etc/hosts"), "hosts");
        assert_eq!(sanitize_filename(r"C:\Users\alice\notes.txt"), "notes.txt");
        assert_eq!(sanitize_filename(""), "attachment");
        assert_eq!(sanitize_filename(".."), "attachment");
        assert_eq!(sanitize_filename("a/b/c.txt"), "c.txt");
        assert!(sanitize_filename(&"x".repeat(200)).len() <= MAX_FILENAME_BYTES);
    }

    #[test]
    fn into_prompt_rejects_rendered_prompt_over_the_limit() {
        let input = ComposerInput {
            prompt: "x".repeat(MAX_PROVIDER_PROMPT_BYTES),
            attachments: vec![TextAttachment {
                filename: "notes.txt".to_owned(),
                content_type: Some("text/plain".to_owned()),
                text: "y".to_owned(),
            }],
            images: Vec::new(),
            extra_fields: Vec::new(),
        };
        let error = input.render_text().unwrap_err();
        assert!(error.message().contains("too large"));
    }
}
