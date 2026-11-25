use data_encoding::BASE64;
use serde_json::{Value, json};
use std::{fs::File, io::Read, path::PathBuf};

pub(crate) const NAME: &str = "torrentx_dashboard";
pub(crate) const URI: &str = "ui://torrentx/dashboard.html";
pub(crate) const MIME: &str = "text/html;profile=mcp-app";
const VIEWS: &[&str] = &[
    "search",
    "releases",
    "files",
    "subtitles",
    "download",
    "season",
];
const MAX_REPORT_BYTES: usize = 192 * 1024;
const MAX_FONT_BYTES: usize = 256 * 1024;

pub(crate) fn tool() -> Value {
    json!({
        "name": NAME,
        "description": "Show or update the TorrentX panel. Open it early for a substantial search or an active download using its existing job ID. For comparisons, file lists, subtitle evidence or season coverage, supply the corresponding compact tool report. The panel reads status and displays evidence; the agent selects releases and files.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "view": {"type": "string", "enum": VIEWS},
                "title": {"type": "string", "maxLength": 160},
                "job_id": {"type": "string", "maxLength": 128, "description": "Existing search_start or execution job ID. Only valid with search or download."},
                "report": {"type": "object", "description": "Compact structuredContent from the corresponding TorrentX tool. Use a smaller report if needed."}
            },
            "additionalProperties": false
        },
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false},
        "_meta":{
            "ui":{"resourceUri": URI},
            "com.google.antigravity/ui":{"entrypoints":[{"type":"aux_pane","title":"TorrentX"}]}
        }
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
    let job_id = string("job_id", 128)?;
    let report = args.get("report");
    if view.is_some_and(|v| !VIEWS.contains(&v)) {
        return Err("Unknown dashboard view.");
    }
    if job_id.is_some() && !matches!(view, Some("search" | "download")) {
        return Err("A job ID requires the search or download view.");
    }
    if !args.is_empty() && (view.is_none() || (job_id.is_none() && report.is_none())) {
        return Err("Supply a view and either a report or a job ID.");
    }
    if let Some(report) = report {
        if !report.is_object() || report.to_string().len() > MAX_REPORT_BYTES {
            return Err("Supply a compact report object of at most 192 KiB.");
        }
    }
    Ok(json!({
        "content":[{"type":"text","text": if view.is_some() {
            "TorrentX dashboard data is ready. Continue to use the original tool response as evidence."
        } else {
            "TorrentX dashboard is ready for the next operation."
        }}],
        "structuredContent":{"view":view,"title":title,"job_id":job_id,"report":report},
        "isError":false
    }))
}
