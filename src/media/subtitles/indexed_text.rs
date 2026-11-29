//! Matroska Cues locate subtitle BlockGroups without traversing A/V packets.
//! https://www.matroska.org/technical/subtitles.html
//! https://www.matroska.org/technical/cues.html
use super::matroska::{TaggedTrack, selected_track, tagged_track};
use crate::{
    SearchError,
    media::{gateway::ReadGateway, matroska::ebml::*},
};
use serde_json::{Value, json};
use std::collections::HashSet;

const TAGS: u64 = 0x1254c367;
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
fn failure(code: &str) -> SearchError {
    SearchError::Runtime(code.into())
}
fn bad() -> SearchError {
    failure("subtitle_index_invalid")
}
fn uint(fields: &[Element<'_>], id: u64) -> Result<Option<u64>, SearchError> {
    field(fields, id)?.map(unsigned).transpose()
}

struct Packet {
    start_ns: u64,
    duration_ns: u64,
    text: String,
}

fn vint(bytes: &[u8]) -> Result<(u64, usize), SearchError> {
    let width = bytes.first().ok_or_else(bad)?.leading_zeros() as usize + 1;
    if width > 8 || bytes.len() < width {
        return Err(bad());
    }
    let value = unsigned(&bytes[..width])? & ((1u64 << (7 * width)) - 1);
    if value == 0 {
        return Err(bad());
    }
    Ok((value, width))
}

async fn cluster_time(reader: &mut Reader<'_>, cluster: Location) -> Result<u64, SearchError> {
    let mut p = cluster.body;
    for _ in 0..64 {
        if p >= cluster.end {
            break;
        }
        let child = reader.header(p).await?;
        if child.unknown_size || child.end > cluster.end {
            return Err(bad());
        }
        if child.id == 0xe7 {
            return unsigned(
                &reader
                    .bytes(child.body, (child.end - child.body) as usize)
                    .await?,
            );
        }
        p = child.end;
    }
    Err(bad())
}

async fn block_location(
    reader: &mut Reader<'_>,
    cluster: Location,
    relative: Option<u64>,
    ordinal: u64,
) -> Result<Location, SearchError> {
    let mut p = match relative {
        Some(offset) => cluster
            .body
            .checked_add(offset)
            .filter(|p| *p < cluster.end)
            .ok_or_else(bad)?,
        None => cluster.body,
    };
    let mut block_number = 0;
    for _ in 0..100_000 {
        if p >= cluster.end {
            break;
        }
        let child = reader.header(p).await?;
        if child.unknown_size || child.end > cluster.end {
            return Err(bad());
        }
        if matches!(child.id, 0xa0 | 0xa3) {
            block_number += 1;
            if relative.is_some() || block_number == ordinal {
                return Ok(child);
            }
        } else if relative.is_some() {
            return Err(bad());
        }
        p = child.end;
    }
    Err(bad())
}

async fn packet(
    reader: &mut Reader<'_>,
    location: Location,
    track: u64,
    cluster_time: u64,
    scale: u64,
    default_duration: Option<u64>,
) -> Result<Packet, SearchError> {
    let mut block = None;
    let mut duration = default_duration;
    if location.id == 0xa3 {
        block = Some(location);
    } else {
        let mut p = location.body;
        while p < location.end {
            let child = reader.header(p).await?;
            if child.unknown_size || child.end > location.end {
                return Err(bad());
            }
            match child.id {
                0xa1 if block.is_none() => block = Some(child),
                0xa1 | 0xa4 => return Err(bad()), // Duplicate Block or changing CodecState.
                0x9b => {
                    duration = Some(
                        unsigned(
                            &reader
                                .bytes(child.body, (child.end - child.body) as usize)
                                .await?,
                        )?
                        .checked_mul(scale)
                        .ok_or_else(bad)?,
                    )
                }
                _ => {}
            }
            p = child.end;
        }
    }
    let block = block.ok_or_else(bad)?;
    let size = (block.end - block.body) as usize;
    let prefix = reader.bytes(block.body, size.min(12)).await?;
    let (number, width) = vint(&prefix)?;
    if number != track
        || size <= width + 3
        || prefix.len() < width + 3
        || prefix[width + 2] & 0x06 != 0
    {
        return Err(bad());
    }
    let offset = i16::from_be_bytes([prefix[width], prefix[width + 1]]) as i128;
    let time = (i128::from(cluster_time) + offset)
        .checked_mul(i128::from(scale))
        .filter(|t| *t >= 0 && *t <= 86_400_000_000_000)
        .ok_or_else(bad)? as u64;
    let duration = duration
        .filter(|n| {
            *n > 0
                && time
                    .checked_add(*n)
                    .is_some_and(|end| end <= 86_400_000_000_000)
        })
        .ok_or_else(bad)?;
    let bytes = reader
        .bytes(block.body + (width + 3) as u64, size - width - 3)
        .await?;
    let text = String::from_utf8(bytes).map_err(|_| bad())?;
    if text.contains('\0') {
        return Err(bad());
    }
    Ok(Packet {
        start_ns: time,
        duration_ns: duration,
        text,
    })
}

fn frame_count(tags: &[u8], uid: u64) -> Result<Option<u64>, SearchError> {
    let mut count = None;
    for tag in children(tags)?.iter().filter(|tag| tag.id == 0x7373) {
        let fields = children(tag.data)?;
        let Some(target) = field(&fields, 0x63c0)? else {
            continue;
        };
        let targets = children(target)?;
        if uint(&targets, 0x63c5)? != Some(uid) {
            continue;
        }
        for simple in fields.iter().filter(|f| f.id == 0x67c8) {
            let values = children(simple.data)?;
            if field(&values, 0x45a3)?.map(text).transpose()?.as_deref() == Some("NUMBER_OF_FRAMES")
            {
                let value = field(&values, 0x4487)?
                    .map(text)
                    .transpose()?
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(bad)?;
                if count.replace(value).is_some() {
                    return Err(bad());
                }
            }
        }
    }
    Ok(count)
}

pub(super) enum TrackSelector<'a> {
    Index(u64),
    TaggedLanguage(&'a str),
}

pub(super) enum Extraction {
    Text(Vec<u8>, Value),
    NeedsSelection(Value),
}

pub(super) async fn extract(
    gateway: &ReadGateway,
    selector: TrackSelector<'_>,
    extension: &str,
) -> Result<Extraction, SearchError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| bad())?;
    let mut reader = Reader {
        gateway,
        client,
        cached: (0, Vec::new()),
        limit: gateway.size,
    };
    let document = reader
        .document()
        .await?
        .ok_or_else(|| failure("unsupported_reference_codec"))?;
    let at = |id| {
        document
            .positions
            .get(&id)
            .copied()
            .ok_or_else(|| failure("subtitle_index_missing"))
    };
    let tracks = reader.element(at(TRACKS)?, TRACKS).await?;
    let track = match selector {
        TrackSelector::Index(index) => selected_track(&tracks, index)?
            .ok_or_else(|| failure("reference_stream_missing"))?,
        TrackSelector::TaggedLanguage(language) => match tagged_track(&tracks, language)? {
            TaggedTrack::Unique(track) => track,
            TaggedTrack::NeedsSelection(value) => return Ok(Extraction::NeedsSelection(value)),
        },
    };
    if !track.timing_supported || !matches!(track.codec, "ass" | "ssa" | "subrip") {
        return Err(failure("unsupported_reference_codec"));
    }
    let expected = if track.codec == "subrip" {
        "srt"
    } else {
        track.codec
    };
    if extension != expected {
        return Err(failure("subtitle_format_mismatch"));
    }
    let info = reader.element(at(INFO)?, INFO).await?;
    let scale = uint(&children(&info)?, 0x2ad7b1)?.unwrap_or(1_000_000);
    if scale == 0 {
        return Err(bad());
    }
    let mut private = String::new();
    let mut uid = None;
    let mut default_duration = None;
    for entry in children(&tracks)?.iter().filter(|t| t.id == 0xae) {
        let fields = children(entry.data)?;
        if uint(&fields, 0xd7)? != Some(track.number) {
            continue;
        }
        if field(&fields, 0x6d80)?.is_some() {
            return Err(failure("unsupported_reference_codec"));
        }
        private = field(&fields, 0x63a2)?
            .map(|bytes| {
                std::str::from_utf8(bytes)
                    .map(str::to_owned)
                    .map_err(|_| bad())
            })
            .transpose()?
            .unwrap_or_default();
        uid = uint(&fields, 0x73c5)?;
        default_duration = uint(&fields, 0x23e383)?;
    }
    let count = if let (Some(uid), Some(p)) = (uid, document.positions.get(&TAGS)) {
        frame_count(&reader.element(*p, TAGS).await?, uid)?
    } else {
        None
    };
    let cues = reader.element(at(CUES)?, CUES).await?;
    let mut packets = Vec::new();
    let mut locations = HashSet::new();
    let mut payload_bytes = 0;
    for point in children(&cues)?.iter().filter(|c| c.id == 0xbb) {
        let point_fields = children(point.data)?;
        let cue_time = uint(&point_fields, 0xb3)?.ok_or_else(bad)?;
        for position in point_fields.iter().filter(|p| p.id == 0xb7) {
            let fields = children(position.data)?;
            if uint(&fields, 0xf7)? != Some(track.number) {
                continue;
            }
            if packets.len() >= 10000 || uint(&fields, 0xea)?.is_some_and(|n| n != 0) {
                return Err(bad());
            }
            let offset = uint(&fields, 0xf1)?.ok_or_else(bad)?;
            let absolute = document
                .segment
                .body
                .checked_add(offset)
                .filter(|p| *p < document.segment.end)
                .ok_or_else(bad)?;
            let cluster = reader.header(absolute).await?;
            if cluster.id != CLUSTER || cluster.end > document.segment.end {
                return Err(bad());
            }
            let time = cluster_time(&mut reader, cluster).await?;
            let location = block_location(
                &mut reader,
                cluster,
                uint(&fields, 0xf0)?,
                uint(&fields, 0x5378)?.unwrap_or(1),
            )
            .await?;
            if !locations.insert(location.body) {
                return Err(bad());
            }
            let packet = packet(
                &mut reader,
                location,
                track.number,
                time,
                scale,
                default_duration,
            )
            .await?;
            if cue_time.checked_mul(scale) != Some(packet.start_ns) {
                return Err(bad());
            }
            if let Some(duration) = uint(&fields, 0xb2)? {
                if duration.checked_mul(scale) != Some(packet.duration_ns) {
                    return Err(bad());
                }
            }
            payload_bytes += packet.text.len();
            if payload_bytes > MAX_OUTPUT {
                return Err(failure("reference_output_limit"));
            }
            packets.push(packet);
        }
    }
    if packets.is_empty() {
        return Err(failure("subtitle_index_missing"));
    }
    if count.is_some_and(|n| n != packets.len() as u64) {
        return Err(failure("subtitle_index_incomplete"));
    }
    let bytes = render(&packets, expected, &private)?;
    Ok(Extraction::Text(
        bytes,
        json!({"stream_index":track.index,"codec":track.codec,"cues_written":packets.len(),"extraction_method":"matroska_indexed_text_blocks","coverage":"all_indexed_packets","container_packet_count":count,"container_packet_count_matches":count.is_some(),"complete_track_verified":false,"timing_changed":false,"timestamp_resolution_ms":if expected=="srt" {1} else {10},"fonts_extracted":false}),
    ))
}

fn timestamp(ns: u64, ass: bool) -> String {
    let unit = if ass { 10_000_000 } else { 1_000_000 };
    let n = (ns + unit / 2) / unit;
    if ass {
        format!(
            "{}:{:02}:{:02}.{:02}",
            n / 360000,
            n / 6000 % 60,
            n / 100 % 60,
            n % 100
        )
    } else {
        format!(
            "{:02}:{:02}:{:02},{:03}",
            n / 3600000,
            n / 60000 % 60,
            n / 1000 % 60,
            n % 1000
        )
    }
}

fn render(packets: &[Packet], extension: &str, private: &str) -> Result<Vec<u8>, SearchError> {
    let private = private.trim_end_matches('\0');
    let mut output = String::new();
    if extension == "srt" {
        let mut sorted: Vec<_> = packets.iter().collect();
        sorted.sort_by_key(|p| p.start_ns);
        for (i, p) in sorted.into_iter().enumerate() {
            output.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                i + 1,
                timestamp(p.start_ns, false),
                timestamp(p.start_ns + p.duration_ns, false),
                p.text.replace("\r\n", "\n").trim_end_matches('\n')
            ));
        }
    } else {
        let format = if extension == "ass" {
            "layer,start,end,style,name,marginl,marginr,marginv,effect,text"
        } else {
            "marked,start,end,style,name,marginl,marginr,marginv,effect,text"
        };
        let mut events = false;
        let mut valid_format = false;
        for line in private.lines() {
            if line.starts_with('[') {
                events = line.trim().eq_ignore_ascii_case("[Events]");
            }
            if events {
                if let Some((key, value)) = line.split_once(':') {
                    if key.trim().eq_ignore_ascii_case("Format") {
                        valid_format = value
                            .split(',')
                            .map(|s| s.trim().to_lowercase())
                            .collect::<Vec<_>>()
                            .join(",")
                            == format;
                    }
                    if key.trim().eq_ignore_ascii_case("Dialogue") {
                        return Err(bad());
                    }
                }
            }
        }
        if !events || !valid_format || !private.contains("[Script Info]") || private.contains('\0')
        {
            return Err(failure("unsupported_reference_codec"));
        }
        output.push_str(private.trim_end_matches('\0'));
        if !output.ends_with('\n') {
            output.push('\n');
        }
        let mut lines = Vec::new();
        for p in packets {
            if p.text.contains(['\r', '\n']) {
                return Err(bad());
            }
            let fields: Vec<_> = p.text.splitn(9, ',').collect();
            if fields.len() != 9 {
                return Err(bad());
            }
            let order = fields[0].parse::<u64>().map_err(|_| bad())?;
            let layer = if extension == "ssa" {
                "Marked=0"
            } else {
                fields[1]
            };
            // ASS stores centiseconds. Like FFmpeg, rescale PTS and duration
            // separately before adding them, rather than rounding their sum.
            let unit = 10_000_000;
            let end = ((p.start_ns + unit / 2) / unit + (p.duration_ns + unit / 2) / unit) * unit;
            lines.push((
                order,
                format!(
                    "Dialogue: {layer},{},{},{},{},{},{},{},{},{}\n",
                    timestamp(p.start_ns, true),
                    timestamp(end, true),
                    fields[2],
                    fields[3],
                    fields[4],
                    fields[5],
                    fields[6],
                    fields[7],
                    fields[8]
                ),
            ));
        }
        lines.sort_by_key(|line| line.0);
        for (_, line) in lines {
            output.push_str(&line);
        }
    }
    if output.len() > MAX_OUTPUT {
        return Err(failure("reference_output_limit"));
    }
    Ok(output.into_bytes())
}
