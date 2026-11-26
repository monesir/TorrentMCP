use data_encoding::BASE64;
use serde_json::{Value, json};
use std::{fs::File, io::Read, path::PathBuf};

pub(crate) const NAME: &str = "torrentx_dashboard";
pub(crate) const URI: &str = "ui://torrentx/dashboard.html";
pub(crate) const MIME: &str = "text/html;profile=mcp-app";
const MAX_REPORT_BYTES: usize = 192 * 1024;
const MAX_FONT_BYTES: usize = 256 * 1024;

pub(crate) fn tool() -> Value {
    json!({
        "name": NAME,
        "description": "Show status for a requested download inside the chat. Call after download or download_watch with its existing job ID, its tool report, or both. The card reads status and never starts a download. Present search and comparison results as chat tables.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "view": {"type": "string", "const": "download"},
                "title": {"type": "string", "maxLength": 160},
                "job_id": {"type": "string", "pattern": "^[a-f0-9]{32}$", "description": "The job_id returned by download or download_watch."},
                "report": {"type": "object", "description": "The structuredContent returned by download or download_watch.", "properties": {
                    "operation": {"type":"string","enum":["download","download_watch"]},
                    "state": {"type":"string","minLength":1}
                },"required":["operation","state"]}
            },
            "anyOf": [{"required":["job_id"]},{"required":["report"]}],
            "additionalProperties": false
        },
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false},
        "_meta":{"ui":{"resourceUri": URI}}
    })
}

pub(crate) fn resource() -> Value {
    json!({"uri": URI, "name": "TorrentX", "mimeType": MIME})
}

pub(crate) fn read() -> Value {
    let mut html = include_str!("mcp_dashboard.html").to_owned();
    let dir = std::env::var_os("TORRENTX_DASHBOARD_FONT_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join("Downloads/Thmanyah-Font-Family")));
    if let Some(dir) = dir {
        let dir = dir.join("thmanyah typeface/thmanyahsans/woff2");
        let mut fonts = Vec::new();
        for (name, weight) in [("Regular", 400), ("Bold", 700)] {
            let path = dir.join(format!("thmanyahsans-{name}.woff2"));
            let Ok(file) = File::open(path) else { continue };
            let mut bytes = Vec::new();
            if file
                .take(MAX_FONT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .is_ok()
                && bytes.len() <= MAX_FONT_BYTES
                && bytes.starts_with(b"wOF2")
            {
                fonts.push(json!({"weight": weight, "bytes": BASE64.encode(&bytes)}));
            }
        }
        html = html.replace(
            "[]; // local Thmanyah",
            &format!("{};", Value::Array(fonts)),
        );
    }
    json!({"contents":[{
        "uri":URI,"mimeType":MIME,"text":html,
        "_meta":{"ui":{"csp":{},"prefersBorder":false}}
    }]})
}

pub(crate) fn call(arguments: Value) -> Result<Value, &'static str> {
    let Some(args) = arguments.as_object() else {
        return Err("Dashboard arguments must be an object.");
    };
    if args
        .keys()
        .any(|k| !matches!(k.as_str(), "view" | "title" | "job_id" | "report"))
    {
        return Err("Unknown dashboard argument.");
    }
    let string = |key, max| {
        args.get(key)
            .map(|value| {
                value
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.chars().count() <= max)
                    .ok_or("Invalid dashboard string.")
            })
            .transpose()
    };
    let view = string("view", 16)?;
    let title = string("title", 160)?;
    let job_id = string("job_id", 32)?;
    let report = args.get("report");
    if view.is_some_and(|v| v != "download") {
        return Err("The TorrentX card is for download status.");
    }
    if job_id.is_some_and(|id| {
        id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err("Use the job ID returned by download or download_watch.");
    }
    if job_id.is_none() && report.is_none() {
        return Err("Supply a download report or its job ID.");
    }
    if let Some(report) = report {
        if !matches!(
            report["operation"].as_str(),
            Some("download" | "download_watch")
        ) || !report["state"]
            .as_str()
            .is_some_and(|state| !state.trim().is_empty())
            || report.to_string().len() > MAX_REPORT_BYTES
        {
            return Err("Supply the download or download_watch report, up to 192 KiB.");
        }
        if let Some(id) = job_id
            && report
                .get("job_id")
                .is_some_and(|job| job.as_str() != Some(id))
        {
            return Err("The report and job ID must refer to the same download.");
        }
    }
    Ok(json!({
        "content":[{"type":"text","text":"TorrentX download card is ready. Use the execution result as evidence."}],
        "structuredContent":{"view":"download","title":title,"job_id":job_id,"report":report},
        "isError":false
    }))
}
