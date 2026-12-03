//! Feed FFprobe original stream metadata and bounded real packets, skipping font payloads.
//!
//! Matroska SeekHead offsets and element lengths allow ranges to be read without
//! fetching intervening attachments. Codec interpretation remains FFprobe's job.
pub(crate) mod ebml;

use super::gateway::ReadGateway;
use crate::SearchError;
use ebml::*;
use std::collections::HashSet;

const ATTACHMENTS: u64 = 0x1941a469;
const TAGS: u64 = 0x1254c367;
const FILE: u64 = 0x61a7;
const FILE_DATA: u64 = 0x465c;
const MAX_SAMPLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROJECTION_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct MatroskaProbeInput {
    pub bytes: Vec<u8>,
    pub omitted_font_payloads: usize,
}

fn encode(id: u64, body: &[u8]) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let start = bytes.iter().position(|value| *value != 0).unwrap();
    let mut output = bytes[start..].to_vec();
    output.extend_from_slice(&((1u64 << 56) | body.len() as u64).to_be_bytes());
    output.extend_from_slice(body);
    output
}

fn packet_track(bytes: &[u8]) -> Result<u64, SearchError> {
    let first = *bytes.first().ok_or_else(invalid)?;
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || bytes.len() < width + 3 {
        return Err(invalid());
    }
    let value = unsigned(&bytes[..width])? & ((1u64 << (width * 7)) - 1);
    if value == 0 {
        return Err(invalid());
    }
    Ok(value)
}

fn media_tracks(bytes: &[u8]) -> Result<HashSet<u64>, SearchError> {
    let mut wanted = HashSet::new();
    let mut numbers = HashSet::new();
    for entry in children(bytes)?.iter().filter(|entry| entry.id == 0xae) {
        let fields = children(entry.data)?;
        let number = field(&fields, 0xd7)?
            .map(unsigned)
            .transpose()?
            .ok_or_else(invalid)?;
        if number == 0 || !numbers.insert(number) {
            return Err(invalid());
        }
        let kind = field(&fields, 0x83)?
            .map(unsigned)
            .transpose()?
            .unwrap_or(0);
        if matches!(kind, 1 | 2) {
            wanted.insert(number);
        }
    }
    Ok(wanted)
}

async fn font_attachments(
    reader: &mut Reader<'_>,
    position: u64,
) -> Result<Option<(Vec<u8>, usize)>, SearchError> {
    let root = reader.header(position).await?;
    if root.id != ATTACHMENTS || root.unknown_size {
        return Err(invalid());
    }
    let mut output = Vec::new();
    let mut at = root.body;
    let mut count = 0;
    while at < root.end {
        let entry = reader.header(at).await?;
        if entry.unknown_size || entry.end > root.end {
            return Err(invalid());
        }
        if entry.id == FILE {
            if count >= 256 {
                return Ok(None);
            }
            let mut fields = Vec::new();
            let mut field_at = entry.body;
            let mut mime = None;
            let mut has_data = false;
            while field_at < entry.end {
                let value = reader.header(field_at).await?;
                if value.unknown_size || value.end > entry.end {
                    return Err(invalid());
                }
                if value.id == FILE_DATA {
                    if has_data || value.end == value.body {
                        return Ok(None);
                    }
                    has_data = true;
                    // Preserve the stream slot, filename and MIME type. Actual font
                    // bytes are not used to determine any reported media property.
                    fields.extend(encode(FILE_DATA, &[0]));
                } else if [0x466e, 0x4660, 0x467e, 0x46ae].contains(&value.id) {
                    if value.end - value.body > 4096 || fields.len() > MAX_METADATA - 4096 {
                        return Ok(None);
                    }
                    let data = reader
                        .bytes(value.body, (value.end - value.body) as usize)
                        .await?;
                    if value.id == 0x4660 {
                        mime = Some(text(&data)?);
                    }
                    fields.extend(encode(value.id, &data));
                }
                field_at = value.end;
            }
            let font = matches!(
                mime.as_deref(),
                Some(
                    "application/x-truetype-font"
                        | "application/vnd.ms-opentype"
                        | "font/ttf"
                        | "font/otf"
                        | "application/x-font-ttf"
                        | "application/x-font"
                )
            );
            if !font || !has_data {
                return Ok(None);
            }
            output.extend(encode(FILE, &fields));
            if output.len() > MAX_METADATA {
                return Ok(None);
            }
            count += 1;
        }
        at = entry.end;
    }
    Ok(Some((encode(ATTACHMENTS, &output), count)))
}

async fn initial_packets(
    reader: &mut Reader<'_>,
    cluster: Location,
    mut wanted: HashSet<u64>,
) -> Result<Option<Vec<u8>>, SearchError> {
    if wanted.is_empty() {
        return Ok(None);
    }
    let mut at = cluster.body;
    let mut payload = Vec::new();
    let mut timestamp = false;
    for _ in 0..4096 {
        if at >= cluster.end {
            break;
        }
        let child = reader.header(at).await?;
        if child.unknown_size || child.end > cluster.end {
            return Err(invalid());
        }
        if [0xe7, 0xa3, 0xa0].contains(&child.id) {
            let size = (child.end - child.body) as usize;
            if size > MAX_METADATA || payload.len() + size > MAX_SAMPLE_BYTES {
                return Ok(None);
            }
            let bytes = reader.bytes(child.body, size).await?;
            if child.id == 0xe7 {
                if timestamp {
                    return Err(invalid());
                }
                timestamp = true;
            } else {
                let block = if child.id == 0xa3 {
                    Some(bytes.as_slice())
                } else {
                    let fields = children(&bytes)?;
                    field(&fields, 0xa1)?
                };
                if let Some(block) = block {
                    wanted.remove(&packet_track(block)?);
                }
            }
            payload.extend(encode(child.id, &bytes));
            if timestamp && wanted.is_empty() {
                return Ok(Some(encode(CLUSTER, &payload)));
            }
        }
        at = child.end;
    }
    Ok(None)
}

pub(crate) async fn probe_input(
    gateway: &ReadGateway,
) -> Result<Option<MatroskaProbeInput>, SearchError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| invalid())?;
    let mut reader = Reader {
        gateway,
        client,
        cached: (0, Vec::new()),
        limit: gateway.size,
    };
    let Some(document) = reader.document().await? else {
        return Ok(None);
    };
    if [INFO, TRACKS, TAGS, ATTACHMENTS]
        .iter()
        .any(|id| document.duplicates.contains(id))
    {
        return Ok(None);
    }
    let (Some(info), Some(tracks), Some(cluster)) = (
        document.positions.get(&INFO),
        document.positions.get(&TRACKS),
        document.first_cluster,
    ) else {
        return Ok(None);
    };
    let info = reader.element(*info, INFO).await?;
    let tracks = reader.element(*tracks, TRACKS).await?;
    let wanted = media_tracks(&tracks)?;
    let mut output = reader.bytes(0, document.ebml_end as usize).await?;
    // Relocated metadata has no source SeekHead/Cues offsets. An unknown-sized
    // Segment and a newly sized sample Cluster keep the compact input valid.
    output.extend_from_slice(&[
        0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    ]);
    output.extend(encode(INFO, &info));
    output.extend(encode(TRACKS, &tracks));
    let mut omitted_font_payloads = 0;
    if let Some(position) = document.positions.get(&ATTACHMENTS) {
        let Some((attachments, count)) = font_attachments(&mut reader, *position).await? else {
            return Ok(None);
        };
        output.extend(attachments);
        omitted_font_payloads = count;
    }
    if let Some(position) = document.positions.get(&TAGS) {
        let tags = reader.element(*position, TAGS).await?;
        output.extend(encode(TAGS, &tags));
    }
    let Some(cluster) = initial_packets(&mut reader, cluster, wanted).await? else {
        return Ok(None);
    };
    output.extend(cluster);
    if output.len() > MAX_PROJECTION_BYTES {
        return Ok(None);
    }
    Ok(Some(MatroskaProbeInput {
        bytes: output,
        omitted_font_payloads,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaInput;
    use std::io::{Seek, SeekFrom, Write};
    use std::sync::atomic::Ordering;

    fn number(id: u64, value: u64) -> Vec<u8> {
        encode(id, &value.to_be_bytes())
    }
    fn track(value: u64, kind: u64, codec: &[u8]) -> Vec<u8> {
        encode(
            0xae,
            &[number(0xd7, value), number(0x83, kind), encode(0x86, codec)].concat(),
        )
    }
    fn head(id: u64, size: u64) -> Vec<u8> {
        let mut header = encode(id, &[]);
        let len = header.len();
        header[len - 8..].copy_from_slice(&((1u64 << 56) | size).to_be_bytes());
        header
    }

    #[tokio::test]
    async fn skips_large_font_payloads_preserves_tracks_and_samples_every_media_track() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large-font.mkv");
        let ebml = encode(0x1a45dfa3, &encode(0x4282, b"matroska"));
        let info = encode(INFO, &number(0x2ad7b1, 1_000_000));
        let tracks = encode(
            TRACKS,
            &[
                track(1, 1, b"V_MPEG4/ISO/AVC"),
                track(2, 2, b"A_FLAC"),
                track(3, 17, b"S_TEXT/ASS"),
            ]
            .concat(),
        );
        let font_bytes = 64 * 1024 * 1024;
        let fields = [
            encode(0x466e, b"font.ttf"),
            encode(0x4660, b"application/x-truetype-font"),
        ]
        .concat();
        let attachment_size =
            fields.len() as u64 + head(FILE_DATA, font_bytes).len() as u64 + font_bytes;
        let font = [
            head(
                ATTACHMENTS,
                head(FILE, attachment_size).len() as u64 + attachment_size,
            ),
            head(FILE, attachment_size),
            fields,
            head(FILE_DATA, font_bytes),
        ]
        .concat();
        let cluster = encode(
            CLUSTER,
            &[
                number(0xe7, 0),
                encode(0xa3, &[0x81, 0, 0, 0x80, 0x11]),
                encode(0xa3, &[0x82, 0, 0, 0x80, 0x22]),
            ]
            .concat(),
        );
        let segment_size =
            (info.len() + tracks.len() + font.len() + cluster.len()) as u64 + font_bytes;
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(
            &[
                ebml,
                head(SEGMENT, segment_size),
                info,
                tracks.clone(),
                font,
            ]
            .concat(),
        )
        .unwrap();
        file.seek(SeekFrom::Current(font_bytes as i64)).unwrap();
        file.write_all(&cluster).unwrap();
        drop(file);
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path }, 65536)
            .await
            .unwrap();
        let result = probe_input(&gateway).await.unwrap().unwrap();
        assert_eq!(result.omitted_font_payloads, 1);
        assert!(
            result
                .bytes
                .windows(tracks.len())
                .any(|bytes| bytes == tracks)
        );
        assert!(
            result
                .bytes
                .windows(5)
                .any(|bytes| bytes == [0x81, 0, 0, 0x80, 0x11])
        );
        assert!(
            result
                .bytes
                .windows(5)
                .any(|bytes| bytes == [0x82, 0, 0, 0x80, 0x22])
        );
        assert!(result.bytes.len() < 4096);
        assert!(gateway.state.bytes_read.load(Ordering::Relaxed) < 32768);
        gateway.stop().await;
    }

    #[tokio::test]
    async fn unknown_formats_and_missing_initial_audio_use_the_existing_probe() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("other", vec![0; 64]),
            (
                "missing-audio",
                [
                    encode(0x1a45dfa3, &encode(0x4282, b"matroska")),
                    head(SEGMENT, 0x00ffffffffffffff),
                    encode(INFO, &number(0x2ad7b1, 1_000_000)),
                    encode(
                        TRACKS,
                        &[track(1, 1, b"V_MPEG4/ISO/AVC"), track(2, 2, b"A_AAC")].concat(),
                    ),
                    encode(
                        CLUSTER,
                        &[number(0xe7, 0), encode(0xa3, &[0x81, 0, 0, 0x80, 1])].concat(),
                    ),
                ]
                .concat(),
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let gateway = ReadGateway::start(&MediaInput::LocalFile { path }, 65536)
                .await
                .unwrap();
            assert!(probe_input(&gateway).await.unwrap().is_none());
            gateway.stop().await;
        }
    }
}
