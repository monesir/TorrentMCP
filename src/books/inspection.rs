use super::{Format, isbn13};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

pub(super) const MAX_EPUB_BYTES: u64 = 64 * 1024 * 1024;
const OPF_LIMIT: u64 = 1024 * 1024;

pub(super) fn inspect(path: &Path) -> Result<Value, &'static str> {
    let (file, size) = open_local(path)?;
    let format = Format::from_path(path.to_str().ok_or("invalid_book_path")?);
    let evidence = match format {
        Some(Format::Epub) if size <= MAX_EPUB_BYTES => epub(file)?,
        Some(Format::Epub) => return Err("epub_size_limit"),
        Some(Format::Pdf) => pdf(file, size)?,
        _ => return Err("unsupported_book_format"),
    };
    Ok(
        json!({"state":"completed","format":format.unwrap().name(),"size_bytes":size,
        "path":path,"evidence":evidence,"complete":null}),
    )
}

pub(super) fn open_local(path: &Path) -> Result<(File, u64), &'static str> {
    if !path.is_absolute() {
        return Err("invalid_book_path");
    }
    let parent = path.parent().ok_or("invalid_book_path")?;
    if !crate::season_audit::valid_directory(parent)
        || crate::season_audit::path_within_root(parent).is_err()
    {
        return Err("invalid_book_path");
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| "book_file_unavailable")?;
    if !metadata.is_file() || crate::season_audit::is_link(&metadata) || metadata.len() == 0 {
        return Err("invalid_book_path");
    }
    let file = File::open(path).map_err(|_| "book_file_unavailable")?;
    Ok((file, metadata.len()))
}

pub(super) fn read_member(
    archive: &mut zip::ZipArchive<impl Read + Seek>,
    name: &str,
    cap: u64,
) -> Result<String, &'static str> {
    let member = archive
        .by_name(name)
        .map_err(|_| "invalid_epub_structure")?;
    if !member.is_file() || member.size() > cap {
        return Err("epub_member_limit");
    }
    let mut text = String::new();
    member
        .take(cap + 1)
        .read_to_string(&mut text)
        .map_err(|_| "invalid_epub_metadata")?;
    if text.len() as u64 > cap {
        return Err("epub_member_limit");
    }
    Ok(text)
}

fn epub(file: File) -> Result<Value, &'static str> {
    const DC: &str = "http://purl.org/dc/elements/1.1/";
    const OPF: &str = "http://www.idpf.org/2007/opf";
    let mut archive = zip::ZipArchive::new(file).map_err(|_| "invalid_epub_structure")?;
    let (package_path, package) = package_source(&mut archive)?;
    let package = roxmltree::Document::parse(&package).map_err(|_| "invalid_epub_metadata")?;
    let root = package.root_element();
    if !root.has_tag_name((OPF, "package")) {
        return Err("invalid_epub_structure");
    }
    let metadata = root
        .children()
        .find(|node| node.has_tag_name((OPF, "metadata")))
        .ok_or("invalid_epub_structure")?;
    let values = |field| {
        metadata
            .children()
            .filter(|node| node.has_tag_name((DC, field)))
            .filter_map(|node| node.text())
            .map(str::trim)
            .filter(|label| !label.is_empty() && label.len() <= 1024)
            .take(24)
            .collect::<Vec<_>>()
    };
    let isbns = values("identifier")
        .into_iter()
        .filter_map(|value| isbn13(value.strip_prefix("urn:isbn:").unwrap_or(value)))
        .collect::<std::collections::BTreeSet<_>>();
    let spine = root
        .children()
        .find(|node| node.has_tag_name((OPF, "spine")))
        .ok_or("invalid_epub_structure")?;
    let manifest = root
        .children()
        .find(|node| node.has_tag_name((OPF, "manifest")));
    let mut hrefs = std::collections::HashMap::new();
    for item in manifest
        .into_iter()
        .flat_map(|manifest| manifest.children())
        .filter(|node| node.has_tag_name((OPF, "item")))
    {
        if let (Some(id), Some(href)) = (item.attribute("id"), item.attribute("href")) {
            if hrefs.insert(id, href).is_some() {
                return Err("invalid_epub_structure");
            }
        }
    }
    let entries: std::collections::HashSet<_> = archive.file_names_raw().collect();
    let mut spine_items = 0;
    let mut linear_spine_items = 0;
    let mut missing = 0;
    for item in spine
        .children()
        .filter(|node| node.has_tag_name((OPF, "itemref")))
    {
        spine_items += 1;
        if item.attribute("linear") == Some("no") {
            continue;
        }
        linear_spine_items += 1;
        let member = item
            .attribute("idref")
            .and_then(|id| hrefs.get(id))
            .and_then(|href| super::comparison::member_path(&package_path, href).ok());
        if member.is_none_or(|name| !entries.contains(name.as_bytes())) {
            missing += 1;
        }
    }
    if spine_items == 0 {
        return Err("invalid_epub_structure");
    }
    Ok(
        json!({"basis":"epub_package_metadata","titles":values("title"),"creators":values("creator"),
        "languages":values("language"),"publishers":values("publisher"),"dates":values("date"),
        "isbn_13":isbns,"package_version":root.attribute("version"),"spine_items":spine_items,
        "archive_entries":archive.len(),"linear_spine_items":linear_spine_items,"missing_linear_spine_entries":missing,
        "structure_status":if linear_spine_items == 0 { "no_linear_spine_entries" }
            else if missing == 0 { "linear_spine_references_present" } else { "linear_spine_references_missing" },
        "content_verified":false}),
    )
}

pub(super) fn package_source(
    archive: &mut zip::ZipArchive<impl Read + Seek>,
) -> Result<(String, String), &'static str> {
    const OCF: &str = "urn:oasis:names:tc:opendocument:xmlns:container";
    if archive.has_duplicate_names() {
        return Err("invalid_epub_structure");
    }
    if archive.len() > 10000 {
        return Err("epub_entry_limit");
    }
    if read_member(archive, "mimetype", 64)? != "application/epub+zip" {
        return Err("invalid_epub_mimetype");
    }
    let container = read_member(archive, "META-INF/container.xml", 65536)?;
    let container = roxmltree::Document::parse(&container).map_err(|_| "invalid_epub_metadata")?;
    let package = container
        .descendants()
        .find(|node| {
            node.has_tag_name((OCF, "rootfile"))
                && node.attribute("media-type") == Some("application/oebps-package+xml")
        })
        .and_then(|node| node.attribute("full-path"))
        .filter(|name| crate::torrent::safe_components(name))
        .ok_or("invalid_epub_structure")?;
    Ok((
        package.to_owned(),
        read_member(archive, package, OPF_LIMIT)?,
    ))
}

fn pdf(mut file: File, size: u64) -> Result<Value, &'static str> {
    let mut header = Vec::new();
    (&mut file)
        .take(1024)
        .read_to_end(&mut header)
        .map_err(|_| "book_file_unavailable")?;
    let version = header
        .windows(8)
        .find_map(|bytes| {
            (bytes.starts_with(b"%PDF-")
                && bytes[5].is_ascii_digit()
                && bytes[6] == b'.'
                && bytes[7].is_ascii_digit())
            .then(|| std::str::from_utf8(&bytes[5..]).expect("ASCII version"))
        })
        .ok_or("invalid_pdf_header")?;
    file.seek(SeekFrom::Start(size.saturating_sub(4096)))
        .map_err(|_| "book_file_unavailable")?;
    let mut tail = Vec::new();
    file.take(4096)
        .read_to_end(&mut tail)
        .map_err(|_| "book_file_unavailable")?;
    let eof_found = tail.windows(5).any(|bytes| bytes == b"%%EOF");
    Ok(
        json!({"basis":"pdf_header_and_tail","pdf_version":version,"eof_marker_found":eof_found,
        "structure_status":if eof_found { "header_and_eof_marker_present" } else { "missing_eof_marker" },
        "page_count":null,"searchable_text":null,"content_verified":false}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_epub_metadata_and_rejects_a_package_escape() {
        let dir = tempfile::tempdir().unwrap();
        for package_path in ["OPS/work.opf", "../work.opf"] {
            let path = dir.path().join("selected.epub");
            let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
            let opt = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, tex) in [
                ("mimetype", "application/epub+zip".to_owned()),
                ("META-INF/container.xml", format!(r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="{package_path}" media-type="application/oebps-package+xml"/></rootfiles></container>"#)),
                ("OPS/work.opf", r#"<package xmlns="http://www.idpf.org/2007/opf" xmlns:dc="http://purl.org/dc/elements/1.1/" version="3.0"><metadata><dc:title>Fixture</dc:title><dc:creator>Test Author</dc:creator><dc:identifier>urn:isbn:9780141439518</dc:identifier><dc:language>en</dc:language></metadata><spine><itemref idref="content"/></spine></package>"#.to_owned()),
            ] {
                zip.start_file(name, opt).unwrap();
                zip.write_all(tex.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
            if package_path.starts_with("..") {
                assert_eq!(
                    epub(File::open(path).unwrap()),
                    Err("invalid_epub_structure")
                );
            } else {
                let evidence = epub(File::open(path).unwrap()).unwrap();
                assert_eq!(evidence["titles"], json!(["Fixture"]));
                assert_eq!(evidence["missing_linear_spine_entries"], 1);
                assert_eq!(
                    evidence["structure_status"],
                    "linear_spine_references_missing"
                );
                assert_eq!(evidence["isbn_13"], json!(["9780141439518"]));
                assert_eq!(evidence["content_verified"], false);
            }
        }
    }

    #[test]
    fn a_pdf_header_cannot_prove_pages_or_text() {
        let mut input = tempfile::tempfile().unwrap();
        let bytes = b"%PDF-1.7\n%%EOF";
        input.write_all(bytes).unwrap();
        input.rewind().unwrap();
        let result = pdf(input, bytes.len() as u64).unwrap();
        assert_eq!(result["pdf_version"], "1.7");
        assert_eq!(result["eof_marker_found"], true);
        assert!(result["searchable_text"].is_null());
        assert!(result["page_count"].is_null());
    }
}
