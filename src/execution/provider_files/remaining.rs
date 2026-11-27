//! Provider-specific manifest and link contracts for existing owned transfers.
use super::{
    ProviderResult, Request, Service, Transport, exact_file, https_link, id_text, manifest,
    public_file, public_receipt, read_config, resolved, status, truthy, unique_ids,
};
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(super) struct Transfer {
    pub(super) state: Value,
    pub(super) ready: bool,
    pub(super) files: Vec<Value>,
    links: Vec<Value>,
}

impl Transfer {
    fn new(state: Value, ready: bool) -> Self {
        Self {
            state,
            ready,
            files: Vec::new(),
            links: Vec::new(),
        }
    }

    fn add(&mut self, id: &Value, path: &Value, size: &Value, link: &Value) -> ProviderResult<()> {
        if self.files.len() >= 10000 {
            return Err("Provider manifest exceeds limit");
        }
        self.files.push(public_file(id, path, size, true)?);
        self.links.push(link.clone());
        Ok(())
    }

    fn indexed(&mut self, path: &str, size: &Value, link: &Value) -> ProviderResult<()> {
        self.add(&json!(self.files.len()), &json!(path), size, link)
    }
}

pub(super) async fn read(
    request: &Request<'_>,
    transport: &Transport<'_>,
    id: &str,
) -> ProviderResult<Value> {
    // Only EasyDebrid needs to read the exact previously registered source.
    let easy_source = if request.service == Service::EasyDebrid {
        Some(owned_easy_source(id).await?)
    } else {
        None
    };
    read_source(request, transport, id, easy_source.as_deref()).await
}

async fn read_source(
    request: &Request<'_>,
    transport: &Transport<'_>,
    id: &str,
    easy_source: Option<&str>,
) -> ProviderResult<Value> {
    let transfer = read_transfer(transport, id, easy_source).await?;
    let Some(file_id) = request.file_id.filter(|_| transfer.ready) else {
        let mut receipt = public_receipt(
            request.service,
            id,
            &transfer.state,
            transfer.ready,
            &transfer.files,
            request.file_id.is_none(),
        );
        if request.service == Service::EasyDebrid && !transfer.ready {
            receipt["state"] = json!("cache_miss");
        }
        return Ok(receipt);
    };
    let file = exact_file(&transfer.files, file_id)?;
    let mut links = selected_links(transport, &transfer, &[file], easy_source).await?;
    let link = links.pop().ok_or("Provider returned no download link")?;
    resolved(request.service, id, file, &link)
}

pub(super) async fn read_transfer(
    transport: &Transport<'_>,
    id: &str,
    easy_source: Option<&str>,
) -> ProviderResult<Transfer> {
    let transfer = match transport.service {
        Service::AllDebrid => all_debrid(transport, id).await?,
        Service::Premiumize => premiumize(transport, id).await?,
        Service::Offcloud => offcloud(transport, id).await?,
        Service::EasyDebrid => {
            easy_debrid(
                transport,
                easy_source.ok_or("Unknown EasyDebrid source identity")?,
            )
            .await?
        }
        _ => unreachable!("These providers have independent read paths"),
    };
    unique_ids(&transfer.files)?;
    Ok(transfer)
}

pub(super) async fn selected_links(
    transport: &Transport<'_>,
    transfer: &Transfer,
    files: &[&Value],
    easy_source: Option<&str>,
) -> ProviderResult<Vec<Value>> {
    if transport.service == Service::EasyDebrid {
        let source = easy_source.ok_or("Unknown EasyDebrid source identity")?;
        return easy_debrid_links(transport, source, files).await;
    }
    let mut links = Vec::with_capacity(files.len());
    for file in files {
        let index = transfer
            .files
            .iter()
            .position(|row| row["id"] == file["id"])
            .ok_or("Selected provider file was not uniquely found")?;
        let link = if transport.service == Service::AllDebrid {
            let selected = https_link(&transfer.links[index])?;
            let reply = transport
                .request(
                    transport
                        .build(Method::POST, "/v4/link/unlock")
                        .form(&[("link", selected)]),
                )
                .await?;
            reply["link"].clone()
        } else {
            transfer.links[index].clone()
        };
        links.push(link);
    }
    Ok(links)
}

async fn easy_debrid_links(
    transport: &Transport<'_>,
    source: &str,
    files: &[&Value],
) -> ProviderResult<Vec<Value>> {
    let reply = transport
        .request(transport.json_post("/link/generate", json!({"url":source})))
        .await?;
    let mut paths = HashMap::new();
    for row in manifest(&reply, "files")? {
        let directories = match row.get("directory") {
            None | Some(Value::Null) => &[][..],
            Some(value) => value
                .as_array()
                .ok_or("Provider manifest unavailable")?
                .as_slice(),
        };
        let mut parts = directories
            .iter()
            .map(|dir| dir.as_str().ok_or("Invalid folder path"))
            .collect::<ProviderResult<Vec<_>>>()?;
        parts.push(
            row["filename"]
                .as_str()
                .ok_or("Provider returned no file name")?,
        );
        if paths.insert(posix_path(&parts), row).is_some() {
            return Err("Provider returned ambiguous paths");
        }
    }
    files
        .iter()
        .map(|file| {
            let path = file["path"]
                .as_str()
                .ok_or("Provider returned invalid file path")?;
            let row = paths.get(path).ok_or("Provider file identity changed")?;
            if !file["size_bytes"].is_null() && file["size_bytes"] != row["size"] {
                return Err("Provider file size changed");
            }
            Ok(row["url"].clone())
        })
        .collect()
}

fn exact_row<'a>(rows: &'a [Value], id: &str, missing: &'static str) -> ProviderResult<&'a Value> {
    let mut matches = rows
        .iter()
        .filter(|row| id_text(&row["id"]).as_deref() == Some(id));
    let row = matches.next().ok_or(missing)?;
    if matches.next().is_some() {
        return Err(missing);
    }
    Ok(row)
}

async fn all_debrid(transport: &Transport<'_>, id: &str) -> ProviderResult<Transfer> {
    let reply = transport
        .request(transport.get("/v4.1/magnet/status").query(&[("id", id)]))
        .await?;
    let row = if let Some(rows) = reply["magnets"].as_array() {
        exact_row(rows, id, "Provider transfer was not found")?
    } else if id_text(&reply["magnets"]["id"]).as_deref() == Some(id) {
        &reply["magnets"]
    } else {
        return Err("Provider transfer was not found");
    };
    let code = row["statusCode"]
        .as_i64()
        .filter(|&code| code < 5)
        .ok_or("Cloud transfer failed")?;
    let mut transfer = Transfer::new(row["status"].clone(), code == 4);
    if transfer.ready {
        let reply = transport
            .request(
                transport
                    .build(Method::POST, "/v4/magnet/files")
                    .form(&[("id[]", id)]),
            )
            .await?;
        let row = exact_row(
            manifest(&reply, "magnets")?,
            id,
            "Provider manifest unavailable",
        )?;
        if truthy(&row["error"]) {
            return Err("Provider manifest unavailable");
        }
        fn walk(
            nodes: &[Value],
            prefix: &str,
            depth: usize,
            transfer: &mut Transfer,
        ) -> ProviderResult<()> {
            if depth > 24 {
                return Err("Provider manifest exceeds limit");
            }
            for node in nodes {
                let name = node["n"].as_str().ok_or("Provider returned no file name")?;
                let path = format!("{prefix}{name}");
                if node.get("e").is_some() {
                    walk(
                        manifest(node, "e")?,
                        &format!("{path}/"),
                        depth + 1,
                        transfer,
                    )?;
                } else {
                    transfer.indexed(&path, &node["s"], &node["l"])?;
                }
            }
            Ok(())
        }
        walk(manifest(row, "files")?, "", 0, &mut transfer)?;
    }
    Ok(transfer)
}

async fn premiumize(transport: &Transport<'_>, id: &str) -> ProviderResult<Transfer> {
    let response = transport.request(transport.get("/transfer/list")).await?;
    let row = exact_row(
        manifest(&response, "transfers")?,
        id,
        "Provider transfer was not found",
    )?;
    if row["status"] == "error" {
        return Err("Cloud transfer failed");
    }
    let mut transfer = Transfer::new(
        row["status"].clone(),
        matches!(row["status"].as_str(), Some("finished" | "seeding")),
    );
    if !transfer.ready {
        return Ok(transfer);
    }
    if let Some(folder) = id_text(&row["folder_id"]).filter(|id| !id.is_empty()) {
        enum Pending {
            Folder(String, String, usize),
            File(Value, String),
        }
        let mut pending = vec![Pending::Folder(folder, String::new(), 0)];
        let mut visited = HashSet::new();
        let mut visited_entries = 0usize;
        while let Some(item) = pending.pop() {
            match item {
                Pending::Folder(folder, prefix, depth) => {
                    if depth > 24 || !visited.insert(folder.clone()) {
                        return Err("Provider manifest exceeds limit");
                    }
                    let reply = transport
                        .request(transport.get("/folder/list").query(&[("id", folder)]))
                        .await?;
                    let files = manifest(&reply, "content")?;
                    visited_entries = visited_entries.saturating_add(files.len());
                    if visited_entries > 10000 {
                        return Err("Provider manifest exceeds limit");
                    }
                    for file in files.iter().rev() {
                        let name = file["name"]
                            .as_str()
                            .ok_or("Provider returned no file name")?;
                        let path = format!("{prefix}{name}");
                        if file["type"] == "folder" {
                            let id = id_text(&file["id"])
                                .filter(|id| !id.is_empty())
                                .ok_or("Provider returned no owned cloud file identity")?;
                            pending.push(Pending::Folder(id, format!("{path}/"), depth + 1));
                        } else {
                            pending.push(Pending::File(file.clone(), path));
                        }
                    }
                }
                Pending::File(file, path) => {
                    transfer.add(&file["id"], &json!(path), &file["size"], &file["link"])?
                }
            }
        }
    } else if let Some(file) = id_text(&row["file_id"]).filter(|id| !id.is_empty()) {
        let detail = transport
            .request(transport.get("/item/details").query(&[("id", file)]))
            .await?;
        transfer.add(
            &row["file_id"],
            detail.get("name").unwrap_or(&row["name"]),
            &detail["size"],
            &detail["link"],
        )?;
    } else {
        return Err("Provider returned no owned cloud file identity");
    }
    Ok(transfer)
}

async fn offcloud(transport: &Transport<'_>, id: &str) -> ProviderResult<Transfer> {
    let reply = transport
        .request(transport.json_post("/cloud/status", json!({"requestId":id})))
        .await?;
    let row = if reply["status"].is_object() {
        &reply["status"]
    } else {
        &reply
    };
    if !row.is_object() {
        return Err("Provider status unavailable");
    }
    if let Some(reported) = row.get("requestId")
        && id_text(reported).as_deref() != Some(id)
    {
        return Err("Provider transfer identity changed");
    }
    if matches!(
        row["status"].as_str(),
        Some("error" | "failed" | "canceled" | "cancelled")
    ) {
        return Err("Cloud transfer failed");
    }
    let mut transfer = Transfer::new(row["status"].clone(), row["status"] == "downloaded");
    if !transfer.ready {
        return Ok(transfer);
    }
    let files = transport
        .request(
            transport
                .get(&format!("/cloud/explore/{id}"))
                .query(&[("format", "detailed")]),
        )
        .await?;
    if files.is_object() {
        if !files["files"].is_array() {
            return Err("Provider manifest unavailable");
        }
        for file in manifest(&files, "files")? {
            https_link(&file["url"])?;
            transfer.add(&file["id"], &file["path"], &file["size"], &file["url"])?;
        }
    } else {
        let files = files.as_array().ok_or("Provider manifest unavailable")?;
        let marker = format!("/{id}/");
        for link in files {
            let parsed = reqwest::Url::parse(https_link(link)?)
                .map_err(|_| "Provider returned an invalid HTTPS link")?;
            let pathname = parsed.path();
            let path = pathname
                .split_once(&marker)
                .map(|(_, tail)| tail)
                .unwrap_or_else(|| pathname.rsplit('/').next().unwrap_or_default());
            let path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
            transfer.indexed(&path, &Value::Null, link)?;
        }
    }
    Ok(transfer)
}

async fn owned_easy_source(id: &str) -> ProviderResult<String> {
    let invalid = "Unknown EasyDebrid source identity";
    if id.len() != 64
        || !id
            .bytes()
            .all(|byte| matches!(byte,b'0'..=b'9'|b'a'..=b'f'))
    {
        return Err(invalid);
    }
    let directory = status::config_directory().ok_or(invalid)?;
    owned_easy_source_in(&directory, id).await
}

pub(super) async fn owned_easy_source_in(
    directory: &std::path::Path,
    id: &str,
) -> ProviderResult<String> {
    let invalid = "Unknown EasyDebrid source identity";
    let value = read_config(
        directory
            .join("torrentx-provider-transfers/easydebrid")
            .join(format!("{id}.json")),
    )
    .await
    .map_err(|_| invalid)?;
    let source = value["source"]
        .as_str()
        .filter(|source| source.starts_with("magnet:?"))
        .ok_or(invalid)?;
    use sha2::{Digest, Sha256};
    if format!("{:x}", Sha256::digest(source.as_bytes())) != id {
        return Err(invalid);
    }
    Ok(source.to_owned())
}

async fn easy_debrid(transport: &Transport<'_>, source: &str) -> ProviderResult<Transfer> {
    let reply = transport
        .request(transport.json_post("/link/lookupdetails", json!({"urls":[source]})))
        .await?;
    let rows = manifest(&reply, "result")?;
    let [row] = rows else {
        return Err("Provider cache response unavailable");
    };
    let ready = row["cached"] == true;
    let mut transfer = Transfer::new(
        if ready {
            json!("cached")
        } else {
            json!("not_cached")
        },
        ready,
    );
    if ready {
        for file in manifest(row, "files")? {
            let name = file["name"]
                .as_str()
                .ok_or("Provider returned no file name")?;
            let path = posix_path(&[file["folder"].as_str().unwrap_or_default(), name]);
            transfer.indexed(&path, &file["size"], &Value::Null)?;
        }
    }
    Ok(transfer)
}

fn posix_path(parts: &[&str]) -> String {
    let (mut prefix, mut names) = ("", Vec::new());
    for part in parts {
        if part.starts_with('/') {
            prefix = if part.starts_with("//") && !part.starts_with("///") {
                "//"
            } else {
                "/"
            };
            names.clear();
        }
        names.extend(part.split('/').filter(|name| !matches!(*name, "" | ".")));
    }
    let result = format!("{prefix}{}", names.join("/"));
    if result.is_empty() {
        ".".to_owned()
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::mock;
    use super::*;

    #[tokio::test]
    async fn all_debrid_preserves_nested_order_and_unlocks_only_selected_file() {
        let status =
            json!({"status":"success","data":{"magnets":{"id":7,"statusCode":4,"status":"Ready"}}});
        let files = json!({"status":"success","data":{"magnets":[{"id":7,"files":[{"n":"season","e":[
            {"n":"one.mkv","s":12,"l":"https://provider.invalid/f/one"},
            {"n":"two.mkv","s":22,"l":"https://provider.invalid/f/two"}]}]}]}});
        let unlock =
            json!({"status":"success","data":{"link":"https://media.invalid/two?token=private"}});
        let (base, server) = mock(vec![
            (200, status.clone()),
            (200, files.clone()),
            (200, status),
            (200, files),
            (200, unlock),
        ])
        .await;
        let transport = Transport::new(Service::AllDebrid, &base, "fixture").unwrap();
        let args = json!({"service":"alldebrid","transfer_id":"7"});
        let value = Request::parse(&args, false)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(value["files"][0]["path"], "season/one.mkv");
        assert_eq!(value["files"][1]["id"], "1");
        assert!(!value.to_string().contains("https://"));
        let args = json!({"service":"alldebrid","transfer_id":"7","file_id":"1"});
        let value = Request::parse(&args, true)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(value["stream"]["size_bytes"], 22);
        assert!(!value["stream"].to_string().contains("private"));
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /v4.1/magnet/status?id=7 "));
        assert!(requests[1].starts_with("POST /v4/magnet/files "));
        assert!(requests[4].ends_with("link=https%3A%2F%2Fprovider.invalid%2Ff%2Ftwo"));
    }

    #[tokio::test]
    async fn premiumize_walk_is_owned_and_cycle_bounded() {
        let rows = json!({"status":"success","transfers":[{"id":"mine","status":"finished","folder_id":"root"},
            {"id":"other","status":"finished","folder_id":"unrelated"}]});
        let top = json!({"status":"success","content":[{"type":"folder","id":"sub","name":"season"},
            {"type":"file","id":"1","name":"trailer.mkv","size":12,"link":"https://private.invalid/trailer"}]});
        let child = json!({"status":"success","content":[{"type":"file","id":"2","name":"episode.mkv",
            "size":20,"link":"https://private.invalid/episode"}]});
        let (base,server)=mock(vec![(200,rows.clone()),(200,top.clone()),(200,child),(200,rows),
            (200,top),(200,json!({"status":"success","content":[{"type":"folder","id":"root","name":"cycle"}]}))]).await;
        let transport = Transport::new(Service::Premiumize, &base, "fixture").unwrap();
        let args = json!({"service":"premiumize","transfer_id":"mine"});
        let value = Request::parse(&args, false)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(value["files"][0]["path"], "season/episode.mkv");
        assert_eq!(value["files"][1]["path"], "trailer.mkv");
        assert!(!value.to_string().contains("https://"));
        assert_eq!(
            Request::parse(&args, false)
                .unwrap()
                .run(&transport)
                .await
                .unwrap_err(),
            "Provider manifest exceeds limit"
        );
        let requests = server.await.unwrap();
        assert!(requests[1].starts_with("GET /folder/list?id=root "));
        assert!(requests[2].starts_with("GET /folder/list?id=sub "));
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("id=unrelated"))
        );
    }

    #[tokio::test]
    async fn offcloud_catalog_redacts_both_manifest_variants_and_uses_query_key() {
        let status = json!({"status":{"status":"downloaded","requestId":"mine"}});
        let urls = json!(["https://media.invalid/mine/Season/episode%2001.mkv?sig=private"]);
        let detailed = json!({"files":[{"id":"chosen","path":"Season/episode 02.mkv","size":37,
            "url":"https://media.invalid/mine/episode2?sig=private"}]});
        let (base, server) = mock(vec![
            (200, status.clone()),
            (200, urls),
            (200, status),
            (200, detailed),
        ])
        .await;
        let transport = Transport::new(Service::Offcloud, &base, "fixture").unwrap();
        let args = json!({"service":"offcloud","transfer_id":"mine"});
        let value = Request::parse(&args, false)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(value["files"][0]["path"], "Season/episode 01.mkv");
        assert!(!value.to_string().contains("private"));
        let args = json!({"service":"offcloud","transfer_id":"mine","file_id":"chosen"});
        let value = Request::parse(&args, true)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(value["stream"]["size_bytes"], 37);
        assert_eq!(
            value["url"],
            "https://media.invalid/mine/episode2?sig=private"
        );
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /cloud/status?key=fixture "));
        assert!(requests[1].starts_with("GET /cloud/explore/mine?key=fixture&format=detailed "));
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("\r\nauthorization:"))
        );
    }

    #[tokio::test]
    async fn easy_debrid_binds_local_source_and_rechecks_generated_file_size() {
        use sha2::{Digest, Sha256};
        let source = format!("magnet:?xt=urn:btih:{}", "7".repeat(40));
        let id = format!("{:x}", Sha256::digest(source.as_bytes()));
        let profile = tempfile::tempdir().unwrap();
        let folder = profile
            .path()
            .join("torrentx-provider-transfers/easydebrid");
        std::fs::create_dir_all(&folder).unwrap();
        let record = folder.join(format!("{id}.json"));
        std::fs::write(&record, json!({"source":source}).to_string()).unwrap();
        assert_eq!(
            owned_easy_source_in(profile.path(), &id).await.unwrap(),
            source
        );
        std::fs::write(
            &record,
            json!({"source":"magnet:?xt=urn:btih:wrong"}).to_string(),
        )
        .unwrap();
        assert!(owned_easy_source_in(profile.path(), &id).await.is_err());
        let cached = json!({"result":[{"cached":true,"files":[{"folder":"Season/./","name":"one.mkv","size":21}]}]});
        let uncached = json!({"result":[{"cached":false}]});
        let changed = json!({"files":[{"directory":["Season"],"filename":"one.mkv","size":23,
            "url":"https://media.invalid/private"}]});
        let same = json!({"files":[{"directory":["Season"],"filename":"one.mkv","size":21,
            "url":"https://media.invalid/valid"}]});
        let (base, server) = mock(vec![
            (200, uncached),
            (200, cached.clone()),
            (200, changed),
            (200, cached),
            (200, same),
        ])
        .await;
        let transport = Transport::new(Service::EasyDebrid, &base, "fixture").unwrap();
        let args = json!({"service":"easydebrid","transfer_id":id});
        let value = read_source(
            &Request::parse(&args, false).unwrap(),
            &transport,
            &id,
            Some(&source),
        )
        .await
        .unwrap();
        assert_eq!(value["state"], "cache_miss");
        assert_eq!(value["capabilities"]["asynchronous_transfer"], false);
        let args = json!({"service":"easydebrid","transfer_id":id,"file_id":"0"});
        let request = Request::parse(&args, true).unwrap();
        assert_eq!(
            read_source(&request, &transport, &id, Some(&source))
                .await
                .unwrap_err(),
            "Provider file size changed"
        );
        let value = read_source(&request, &transport, &id, Some(&source))
            .await
            .unwrap();
        assert_eq!(value["stream"]["filename"], "Season/one.mkv");
        assert_eq!(value["url"], "https://media.invalid/valid");
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /link/lookupdetails "));
        assert!(requests[2].starts_with("POST /link/generate "));
        assert!(requests.iter().all(|request| request.contains(&source)));
    }
}
