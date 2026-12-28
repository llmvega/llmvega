//! Reading the text of documents and images: `/v1/ocr`, in Mistral's OCR API's shape, routed to a
//! model group's deployments as any model call is, and paid by the page (`ocr_cost_per_page`).
//!
//! The document is a `document_url` or an `image_url` (either may be a `data:` URL), or a
//! `{type: "file", file_id}` naming a file the caller uploaded to `/v1/files`, which is sent as a
//! `data:` URL. Vector stores use the same call to read PDFs and images added to them.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Extension, State},
    http::HeaderMap,
    response::Response,
};
use base64::Engine as _;
use futures::StreamExt;
use lv_core::{ExecMeta, ForwardBody};
use lv_router::ModelAccess;
use lv_types::{ErrorKind, LvError};
use serde_json::{Value, json};

use crate::{
    AppState, AuthContext,
    handlers::{error_response, forward_json, new_call_id},
    metering::Kind,
};

/// The most a file sent for reading may hold.
const MAX_FILE_BYTES: usize = 50 * 1024 * 1024;

/// The media type of a file by its name; `None` for what OCR does not read.
pub(crate) fn media_type(filename: &str) -> Option<&'static str> {
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    Some(match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "tif" | "tiff" => "image/tiff",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => return None,
    })
}

/// A file as the document of an OCR request: an image as `image_url`, anything else as
/// `document_url`, each a `data:` URL.
pub(crate) fn document_for(filename: &str, content: &[u8]) -> Result<Value, LvError> {
    let mime = media_type(filename).ok_or_else(|| {
        LvError::bad_request(format!(
            "`{filename}` cannot be read for its text: PDFs, Word and PowerPoint documents and images can"
        ))
    })?;
    let url = format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(content));
    Ok(if mime.starts_with("image/") {
        json!({"type": "image_url", "image_url": url})
    } else {
        json!({"type": "document_url", "document_url": url, "document_name": filename})
    })
}

/// Replaces a `{type: "file", file_id}` document with the caller's file.
async fn resolve_file(state: &AppState, auth: &AuthContext, body: &mut Value) -> Result<(), LvError> {
    let Some(doc) = body.get("document") else {
        return Err(LvError::bad_request("`document` is required: a `document_url`, an `image_url` or a `file`")
            .with_param("document"));
    };
    if doc.get("type").and_then(Value::as_str) != Some("file") {
        return Ok(());
    }
    let id = doc
        .get("file_id")
        .and_then(Value::as_str)
        .ok_or_else(|| LvError::bad_request("a `file` document needs its `file_id`").with_param("document"))?
        .to_string();
    let store = crate::files::store_for(state, auth)?;
    let missing = || LvError::new(ErrorKind::NotFound, format!("no file `{id}`"));
    let file = store.get_file(&id).await.map_err(|e| match e {
        lv_store::StoreError::NotFound => missing(),
        _ => LvError::new(ErrorKind::ServiceUnavailable, "files cannot be read just now"),
    })?;
    if file.bytes as usize > MAX_FILE_BYTES {
        return Err(LvError::bad_request("the file is too large to read, at most 50 MiB"));
    }
    let content = store
        .file_content(&id)
        .await
        .map_err(|_| LvError::new(ErrorKind::ServiceUnavailable, "files cannot be read just now"))?;
    body["document"] = document_for(&file.filename, &content)?;
    Ok(())
}

/// `POST /v1/ocr`.
pub(crate) async fn ocr(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut json: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return error_response(&state, &new_call_id(), LvError::bad_request("the body must be a JSON object")),
    };
    if let Err(e) = resolve_file(&state, &auth, &mut json).await {
        return error_response(&state, &new_call_id(), e);
    }
    let body = Bytes::from(serde_json::to_vec(&json).unwrap_or_default());
    forward_json(&state, &auth, (Kind::Ocr, "ocr"), &headers, &body, None).await
}

/// What reading a document found: its pages' text, and how many pages were paid for.
pub(crate) struct Read {
    pub text: String,
    pub pages: u64,
    pub meta: ExecMeta,
}

/// Reads a file's text through `model`, for a caller already admitted to it.
pub(crate) async fn read(
    state: &AppState,
    access: &ModelAccess,
    model: &str,
    filename: &str,
    content: &[u8],
) -> Result<Read, LvError> {
    let body = json!({"model": model, "document": document_for(filename, content)?});
    let out = state.engine.forward(model, "ocr", &ForwardBody::Json(body), access).await?;
    let mut bytes = Vec::new();
    let mut stream = out.response.body;
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|_| LvError::new(ErrorKind::ApiConnection, "the OCR model did not answer JSON"))?;
    let pages = doc.get("pages").and_then(Value::as_array).cloned().unwrap_or_default();
    let text = pages
        .iter()
        .filter_map(|p| p.get("markdown").and_then(Value::as_str))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let paid = doc.pointer("/usage_info/pages_processed").and_then(Value::as_u64).unwrap_or(pages.len() as u64);
    Ok(Read { text, pages: paid, meta: out.meta })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_sent_as_documents_or_images_by_their_kind() {
        let pdf = document_for("Report.PDF", b"%PDF").unwrap();
        assert_eq!(pdf["type"], "document_url");
        assert_eq!(pdf["document_url"], "data:application/pdf;base64,JVBERg==");
        let png = document_for("scan.png", b"x").unwrap();
        assert_eq!(png, json!({"type": "image_url", "image_url": "data:image/png;base64,eA=="}));
        assert!(document_for("notes.txt", b"x").unwrap_err().message.contains("cannot be read for its text"));
        assert!(document_for("no-extension", b"x").is_err());
    }
}
