//! Files a page hands to its client, saved where `Browser.setDownloadBehavior`
//! (or its older `Page` form) says. Until a client configures a context,
//! attachments load as documents and nothing is written to disk.

use std::path::{Path, PathBuf};
use std::time::Duration;

use obscura_browser::{CapturedDownload, DownloadPolicy};
use serde_json::{json, Value};

use crate::dispatch::CdpContext;
use crate::types::CdpEvent;

const MAX_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_NAME_BYTES: usize = 200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Behavior {
    Deny,
    Allow,
    AllowAndName,
}

#[derive(Clone, Debug)]
pub(crate) struct DownloadSettings {
    behavior: Behavior,
    directory: PathBuf,
    events: bool,
    session: Option<String>,
}

pub(crate) fn policy(settings: Option<&DownloadSettings>) -> Option<DownloadPolicy> {
    settings.map(|_| DownloadPolicy { max_bytes: MAX_DOWNLOAD_BYTES, intercept_attachment: true })
}

pub(crate) fn configure_browser(
    params: &Value, ctx: &mut CdpContext, session: &Option<String>,
) -> Result<Value, String> {
    let context_id = match params.get("browserContextId").and_then(Value::as_str) {
        Some(id) => ctx.browser_context(id).ok_or_else(|| format!("Browser context not found: {id}"))?.id.clone(),
        None => ctx.default_context.id.clone(),
    };
    configure(params, ctx, session, context_id)
}

pub(crate) fn configure_page(
    params: &Value, ctx: &mut CdpContext, session: &Option<String>,
) -> Result<Value, String> {
    let context_id = ctx.get_session_page(session).ok_or("No page for session")?.context.id.clone();
    configure(params, ctx, session, context_id)
}

fn configure(
    params: &Value, ctx: &mut CdpContext, session: &Option<String>, context_id: String,
) -> Result<Value, String> {
    let behavior = match params.get("behavior").and_then(Value::as_str).ok_or("behavior required")? {
        "default" => None,
        "deny" => Some(Behavior::Deny),
        "allow" => Some(Behavior::Allow),
        "allowAndName" => Some(Behavior::AllowAndName),
        other => return Err(format!("Invalid download behavior: {other}")),
    };
    let directory = params.get("downloadPath").and_then(Value::as_str).unwrap_or_default();
    if matches!(behavior, Some(Behavior::Allow | Behavior::AllowAndName)) && directory.is_empty() {
        return Err("downloadPath required for this behavior".into());
    }
    let settings = behavior.map(|behavior| DownloadSettings {
        behavior,
        directory: directory.into(),
        events: params.get("eventsEnabled").and_then(Value::as_bool) == Some(true),
        session: session.clone(),
    });
    for page in ctx.pages.iter_mut().filter(|page| page.context.id == context_id) {
        page.set_download_policy(policy(settings.as_ref()));
    }
    ctx.interrupt_routes.set_download_settings(&context_id, settings);
    Ok(json!({}))
}

/// Save what an `<a download>` points at.
pub(crate) async fn save_link(
    ctx: &mut CdpContext, page_id: &str, url: &str, name: &str, bytes: Option<Vec<u8>>,
) {
    let named = |mut download: CapturedDownload| {
        // A filename from the server wins over the one in the link.
        if download.suggested_filename.is_none() && !name.is_empty() {
            download.suggested_filename = Some(name.to_string());
        }
        download
    };
    let empty = CapturedDownload {
        url: url.to_string(), suggested_filename: None, content_type: None, bytes: Vec::new(),
    };
    if let Some(bytes) = bytes {
        return deliver(ctx, page_id, named(CapturedDownload { bytes, ..empty }), true);
    }
    let Some(page) = ctx.get_page(page_id) else { return; };
    let (download, complete) = match tokio::time::timeout(FETCH_TIMEOUT, page.fetch_download(url)).await {
        Ok(Ok(download)) => (download, true),
        Ok(Err(error)) => {
            tracing::warn!("download failed: {error}");
            (empty, false)
        }
        Err(_) => {
            tracing::warn!("download timed out");
            (empty, false)
        }
    };
    deliver(ctx, page_id, named(download), complete);
}

/// Write a finished download and report it. An incomplete one is announced
/// and then canceled, so a client waiting on it is not left hanging.
pub(crate) fn deliver(ctx: &mut CdpContext, page_id: &str, download: CapturedDownload, complete: bool) {
    let Some(page) = ctx.get_page(page_id) else { return; };
    let frame_id = page.frame_id.clone();
    let Some(settings) = ctx.interrupt_routes.download_settings(&page.context.id) else { return; };
    let guid = uuid::Uuid::new_v4().to_string();
    let name = file_name(download.suggested_filename.as_deref(), &download.url);
    let written = if complete && settings.behavior != Behavior::Deny {
        let target = match settings.behavior {
            Behavior::AllowAndName => settings.directory.join(&guid),
            _ => unused_path(&settings.directory, &name),
        };
        std::fs::create_dir_all(&settings.directory)
            .and_then(|()| std::fs::write(&target, &download.bytes))
            .map_err(|error| tracing::warn!("could not save download: {error}"))
            .is_ok()
    } else { false };
    if !settings.events { return; }
    let size = download.bytes.len();
    let mut emit = |method: &str, params: Value| ctx.pending_events.push(CdpEvent {
        method: method.into(), params, session_id: settings.session.clone(),
    });
    emit("Browser.downloadWillBegin", json!({
        "frameId": frame_id, "guid": guid, "url": download.url, "suggestedFilename": name,
    }));
    emit("Browser.downloadProgress", json!({
        "guid": guid,
        "totalBytes": size,
        "receivedBytes": if written { size } else { 0 },
        "state": if written { "completed" } else { "canceled" },
    }));
}

/// A plain file name: whatever the page or server suggests never leaves the
/// download directory.
fn file_name(suggested: Option<&str>, url: &str) -> String {
    let from_url = || {
        let url = url::Url::parse(url).ok()?;
        let segment = matches!(url.scheme(), "http" | "https" | "file")
            .then(|| url.path_segments()?.next_back().map(percent_decode))??;
        Some(segment)
    };
    suggested.and_then(plain_name)
        .or_else(|| from_url().as_deref().and_then(plain_name))
        .unwrap_or_else(|| "download".into())
}

fn plain_name(name: &str) -> Option<String> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last.chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_start_matches('.');
    if clean.len() <= MAX_NAME_BYTES { return (!clean.is_empty()).then(|| clean.to_string()); }
    // Keep the extension when shortening.
    let extension = clean.rfind('.').map(|dot| &clean[dot..]).filter(|ext| ext.len() <= 20).unwrap_or("");
    let mut end = MAX_NAME_BYTES - extension.len();
    while !clean.is_char_boundary(end) { end -= 1; }
    Some(format!("{}{extension}", &clean[..end]))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = (bytes[index] == b'%').then(|| text.get(index + 1..index + 3)).flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => { out.push(byte); index += 3; }
            None => { out.push(bytes[index]); index += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unused_path(directory: &Path, name: &str) -> PathBuf {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    std::iter::once(directory.join(name))
        .chain((1..1000).map(|n| directory.join(format!("{stem} ({n}){extension}"))))
        .find(|path| !path.exists())
        .unwrap_or_else(|| directory.join(uuid::Uuid::new_v4().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_names_cannot_leave_the_directory() {
        assert_eq!(file_name(Some("../../etc/passwd"), ""), "passwd");
        assert_eq!(file_name(Some("..\\..\\boot.ini"), ""), "boot.ini");
        assert_eq!(file_name(Some(".."), "https://example.test/a%20b.zip?x=1"), "a b.zip");
        assert_eq!(file_name(None, "https://example.test/%2e%2e%2fx.sh"), "x.sh");
        assert_eq!(file_name(None, "https://example.test/"), "download");
        assert_eq!(file_name(None, "data:text/plain,hi"), "download");
        let long = file_name(Some(&format!("{}.pdf", "é".repeat(300))), "");
        assert!(long.len() <= MAX_NAME_BYTES && long.ends_with(".pdf"));
    }
}
