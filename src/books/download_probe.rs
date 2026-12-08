//! Bounded format checks for direct links from the Arabic book providers.
use reqwest::{Client, header};
use serde_json::{Value, json};
use std::{sync::OnceLock, time::Duration};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_LINK_CHECKS: usize = 8;

fn approved_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            matches!(
                host,
                "archive.org"
                    | "zenodo.org"
                    | "d1.islamhouse.com"
                    | "ws-export.wmcloud.org"
                    | "www.gutenberg.org"
                    | "mc.dlib.nyu.edu"
            ) || host.ends_with(".archive.org")
        })
}

fn file_signature(format: &str, bytes: &[u8], mime: &str) -> bool {
    let zip = bytes.starts_with(b"PK\x03\x04");
    match format {
        "pdf" => bytes.starts_with(b"%PDF-"),
        "epub" => {
            zip && (mime == "application/epub+zip"
                || bytes
                    .windows(b"mimetypeapplication/epub+zip".len())
                    .any(|field| field == b"mimetypeapplication/epub+zip"))
        }
        "mp3" => {
            bytes.starts_with(b"ID3")
                || bytes
                    .get(..2)
                    .is_some_and(|head| head[0] == 0xff && head[1] & 0xe0 == 0xe0)
        }
        "m4a" | "m4b" => bytes.get(4..8) == Some(b"ftyp"),
        "wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "flac" => bytes.starts_with(b"fLaC"),
        "ogg" | "opus" => bytes.starts_with(b"OggS"),
        "zip" | "cbz" | "docx" => zip,
        "rar" | "cbr" => bytes.starts_with(b"Rar!\x1a\x07"),
        "7z" => bytes.starts_with(b"7z\xbc\xaf\x27\x1c"),
        "mobi" | "azw3" => bytes.get(60..68) == Some(b"BOOKMOBI"),
        "djvu" => bytes.starts_with(b"AT&TFORM"),
        "rtf" => bytes.starts_with(b"{\\rtf"),
        "doc" => bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
        "txt" => mime == "text/plain" && !bytes.is_empty() && !bytes.starts_with(b"<"),
        _ => false,
    }
}

pub(super) async fn verify(
    mut report: Value,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let files = report["files"].take();
    let files = files.as_array().ok_or("invalid_catalog_response")?;
    let (selected, skipped) = files.split_at(files.len().min(MAX_LINK_CHECKS));
    // The resolver is called only after selection. Keep one small request per
    // candidate and bound concurrent calls, including for multi-track items.
    use futures_util::{StreamExt, stream};
    let outcomes = stream::iter(selected.iter().cloned().map(|mut file| async move {
        let format = file["format"].as_str().ok_or("unknown_file_format")?;
        let url = file["url"].as_str().ok_or("missing_file_url")?;
        let mime = probe(url, format, cancel).await;
        match mime {
            Ok(mime) => {
                file["verification"] = json!("file_header");
                file["content_type"] = json!(mime);
                Ok(file)
            }
            Err(code) => Err(code),
        }
    }))
    .buffered(4)
    .collect::<Vec<_>>()
    .await;
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    let mut verified = Vec::new();
    let mut rejected = std::collections::BTreeMap::new();
    for outcome in outcomes {
        match outcome {
            Ok(file) => verified.push(file),
            Err(code) => *rejected.entry(code).or_insert(0) += 1,
        }
    }
    if verified.is_empty() {
        report["state"] = json!("failed");
        report["error"] = json!({"code":"no_verified_download_files"});
    }
    report["files"] = json!(verified);
    report["unchecked_count"] = json!(skipped.len());
    report["failed_checks"] = json!(rejected);
    Ok(report)
}

async fn probe(
    raw: &str,
    format: &str,
    cancel: &CancellationToken,
) -> Result<String, &'static str> {
    let url = Url::parse(raw)
        .ok()
        .filter(approved_url)
        .ok_or("download_host_not_verified")?;
    static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            Client::builder()
                .timeout(Duration::from_secs(9))
                .redirect(reqwest::redirect::Policy::custom(|next| {
                    if next.previous().len() < 5 && approved_url(next.url()) {
                        next.follow()
                    } else {
                        next.stop()
                    }
                }))
                .user_agent("TorrentX/0.8.7 (book download verification)")
                .build()
        })
        .as_ref()
        .map_err(|_| "catalog_client_unavailable")?;
    let operation = async {
        let mut response = client
            .get(url)
            .header(header::RANGE, "bytes=0-511")
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|_| "file_probe_failed")?;
        if !response.status().is_success() {
            return Err("download_http_error");
        }
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if mime == "text/html" || mime == "application/json" {
            return Err("download_response_is_page");
        }
        let mut prefix = Vec::with_capacity(512);
        while prefix.len() < 512 {
            let Some(chunk) = response.chunk().await.map_err(|_| "file_probe_failed")? else {
                break;
            };
            prefix.extend_from_slice(&chunk[..chunk.len().min(512 - prefix.len())]);
        }
        if file_signature(format, &prefix, &mime) {
            Ok(mime)
        } else {
            Err("download_format_mismatch")
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = operation => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_prefix_instead_of_accepting_success_for_a_page() {
        assert!(file_signature(
            "pdf",
            b"%PDF-1.7",
            "application/octet-stream"
        ));
        assert!(!file_signature(
            "pdf",
            b"<html>error</html>",
            "application/pdf"
        ));
        assert!(file_signature(
            "epub",
            b"PK\x03\x04payload",
            "application/epub+zip"
        ));
        assert!(!file_signature(
            "epub",
            b"PK\x03\x04payload",
            "application/zip"
        ));
    }

    #[test]
    fn accepts_only_known_file_origins_and_archive_mirrors() {
        assert!(approved_url(
            &Url::parse("https://ia123.us.archive.org/item").unwrap()
        ));
        for bad in [
            "https://archive.org.example.com/",
            "http://archive.org/",
            "https://u@archive.org/",
            "https://127.0.0.1/",
        ] {
            assert!(!approved_url(&Url::parse(bad).unwrap()));
        }
    }
}
