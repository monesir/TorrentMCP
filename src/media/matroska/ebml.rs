//! Shared bounded EBML reads for media metadata and subtitle index sampling.
use crate::{SearchError, media::gateway::ReadGateway};
use std::collections::{HashMap, HashSet};

pub(crate) const SEGMENT: u64 = 0x18538067;
pub(crate) const SEEK_HEAD: u64 = 0x114d9b74;
pub(crate) const INFO: u64 = 0x1549a966;
pub(crate) const TRACKS: u64 = 0x1654ae6b;
pub(crate) const CUES: u64 = 0x1c53bb6b;
pub(crate) const CLUSTER: u64 = 0x1f43b675;
pub(crate) const MAX_METADATA: usize = 2 * 1024 * 1024;

pub(crate) fn invalid() -> SearchError {
    SearchError::Runtime("reference_index_invalid".into())
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Location {
    pub(crate) id: u64,
    pub(crate) body: u64,
    pub(crate) end: u64,
    pub(crate) unknown_size: bool,
}

pub(crate) fn header(bytes: &[u8], position: u64, limit: u64) -> Result<Location, SearchError> {
    let first = *bytes.first().ok_or_else(invalid)?;
    let id_width = first.leading_zeros() as usize + 1;
    if id_width > 4 {
        return Err(invalid());
    }
    let size_first = *bytes.get(id_width).ok_or_else(invalid)?;
    let size_width = size_first.leading_zeros() as usize + 1;
    if size_width > 8 || bytes.len() < id_width + size_width {
        return Err(invalid());
    }
    let id = unsigned(&bytes[..id_width])?;
    let mask = (1u64 << (size_width * 7)) - 1;
    let size = unsigned(&bytes[id_width..id_width + size_width])? & mask;
    let body = position
        .checked_add((id_width + size_width) as u64)
        .ok_or_else(invalid)?;
    let unknown_size = size == mask;
    let end = if unknown_size {
        limit
    } else {
        body.checked_add(size).ok_or_else(invalid)?
    };
    if body > end || end > limit {
        return Err(invalid());
    }
    Ok(Location {
        id,
        body,
        end,
        unknown_size,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct Element<'a> {
    pub(crate) id: u64,
    pub(crate) data: &'a [u8],
}

pub(crate) fn children(mut bytes: &[u8]) -> Result<Vec<Element<'_>>, SearchError> {
    let mut elements = Vec::new();
    while !bytes.is_empty() {
        if elements.len() >= 100_000 {
            return Err(invalid());
        }
        let location = header(bytes, 0, bytes.len() as u64)?;
        if location.unknown_size || location.end == 0 {
            return Err(invalid());
        }
        elements.push(Element {
            id: location.id,
            data: &bytes[location.body as usize..location.end as usize],
        });
        bytes = &bytes[location.end as usize..];
    }
    Ok(elements)
}

pub(crate) fn field<'a>(
    elements: &[Element<'a>],
    id: u64,
) -> Result<Option<&'a [u8]>, SearchError> {
    let mut found = elements.iter().filter(|element| element.id == id);
    let value = found.next().map(|element| element.data);
    if found.next().is_some() {
        return Err(invalid());
    }
    Ok(value)
}

pub(crate) fn unsigned(bytes: &[u8]) -> Result<u64, SearchError> {
    if bytes.is_empty() || bytes.len() > 8 {
        return Err(invalid());
    }
    Ok(bytes
        .iter()
        .fold(0, |value, byte| (value << 8) | u64::from(*byte)))
}

pub(crate) fn float(bytes: &[u8]) -> Result<f64, SearchError> {
    let value = match bytes.len() {
        4 => f32::from_be_bytes(bytes.try_into().unwrap()) as f64,
        8 => f64::from_be_bytes(bytes.try_into().unwrap()),
        _ => return Err(invalid()),
    };
    if !value.is_finite() {
        return Err(invalid());
    }
    Ok(value)
}

pub(crate) fn text(bytes: &[u8]) -> Result<String, SearchError> {
    if bytes.len() > 4096 {
        return Err(invalid());
    }
    Ok(std::str::from_utf8(bytes)
        .map_err(|_| invalid())?
        .trim_end_matches('\0')
        .to_owned())
}

pub(crate) struct Reader<'a> {
    pub(crate) gateway: &'a ReadGateway,
    pub(crate) client: reqwest::Client,
    pub(crate) cached: (u64, Vec<u8>),
    pub(crate) limit: u64,
}

impl Reader<'_> {
    pub(crate) async fn bytes(
        &mut self,
        offset: u64,
        count: usize,
    ) -> Result<Vec<u8>, SearchError> {
        let end = offset.checked_add(count as u64).ok_or_else(invalid)?;
        if end > self.gateway.size || count > MAX_METADATA {
            return Err(invalid());
        }
        let (start, data) = &self.cached;
        if offset >= *start && end <= *start + data.len() as u64 {
            return Ok(data[(offset - start) as usize..(end - start) as usize].to_vec());
        }
        let wanted = (count.max(4096) as u64).min(self.gateway.size - offset) as usize;
        let mut data = Vec::with_capacity(wanted);
        while data.len() < wanted {
            let start = offset + data.len() as u64;
            let length = (wanted - data.len()).min(256 * 1024);
            if let Some(bytes) = self.gateway.local_range(start, length).await {
                data.extend_from_slice(&bytes?);
                continue;
            }
            let response = self
                .client
                .get(&self.gateway.url)
                .header(
                    "Range",
                    format!("bytes={start}-{}", start + length as u64 - 1),
                )
                .send()
                .await
                .map_err(|_| SearchError::Runtime("reference_read_failed".into()))?;
            if response.status() == 503
                || (response.status() == 206
                    && response.content_length().is_some_and(|n| n < length as u64))
            {
                return Err(SearchError::Runtime("read_budget_exceeded".into()));
            }
            if response.status() != 206 || response.content_length() != Some(length as u64) {
                return Err(SearchError::Runtime("reference_read_failed".into()));
            }
            let bytes = response.bytes().await.map_err(|_| invalid())?;
            if bytes.len() != length {
                return Err(invalid());
            }
            data.extend_from_slice(&bytes);
        }
        let result = data[..count].to_vec();
        self.cached = (offset, data);
        Ok(result)
    }

    pub(crate) async fn header(&mut self, position: u64) -> Result<Location, SearchError> {
        let available = self
            .gateway
            .size
            .checked_sub(position)
            .ok_or_else(invalid)?;
        let bytes = self.bytes(position, available.min(12) as usize).await?;
        header(&bytes, position, self.limit)
    }

    pub(crate) async fn element(
        &mut self,
        position: u64,
        expected: u64,
    ) -> Result<Vec<u8>, SearchError> {
        let location = self.header(position).await?;
        if location.id != expected || location.unknown_size {
            return Err(invalid());
        }
        self.bytes(
            location.body,
            (location.end - location.body)
                .try_into()
                .map_err(|_| invalid())?,
        )
        .await
    }
}

#[derive(Debug)]
pub(crate) struct Document {
    pub(crate) ebml_end: u64,
    pub(crate) segment: Location,
    pub(crate) positions: HashMap<u64, u64>,
    pub(crate) duplicates: HashSet<u64>,
    pub(crate) first_cluster: Option<Location>,
}

impl Reader<'_> {
    pub(crate) async fn document(&mut self) -> Result<Option<Document>, SearchError> {
        self.document_for(&[]).await
    }

    /// Stop once the requested header locations are known. Subtitle-track
    /// discovery must not wait for later attachments, Clusters or Cues.
    pub(crate) async fn document_for(
        &mut self,
        required: &[u64],
    ) -> Result<Option<Document>, SearchError> {
        let signature = self.bytes(0, self.gateway.size.min(4) as usize).await?;
        if signature != [0x1a, 0x45, 0xdf, 0xa3] {
            return Ok(None);
        }
        let ebml = self.header(0).await?;
        if ebml.unknown_size || ebml.end > 4096 {
            return Err(invalid());
        }
        let segment = self.header(ebml.end).await?;
        if segment.id != SEGMENT {
            return Err(invalid());
        }
        self.limit = segment.end;
        let mut positions = HashMap::new();
        let mut duplicates = HashSet::new();
        let mut first_cluster = None;
        let mut seek_heads = Vec::new();
        let mut position = segment.body;
        for _ in 0..64 {
            if position >= segment.end {
                break;
            }
            let child = self.header(position).await?;
            if child.id == CLUSTER {
                first_cluster = Some(child);
                break;
            }
            if child.unknown_size {
                return Err(invalid());
            }
            if let Some(previous) = positions.insert(child.id, position) {
                if [INFO, TRACKS, CUES].contains(&child.id) && previous != position {
                    return Err(invalid());
                }
                if previous != position {
                    duplicates.insert(child.id);
                }
            }
            if child.id == SEEK_HEAD {
                seek_heads.push(position);
            }
            if !required.is_empty() && required.iter().all(|id| positions.contains_key(id)) {
                break;
            }
            position = child.end;
        }
        let mut visited = HashSet::new();
        while let Some(position) = seek_heads.pop() {
            if !required.is_empty() && required.iter().all(|id| positions.contains_key(id)) {
                break;
            }
            if !visited.insert(position) {
                continue;
            }
            if visited.len() > 8 {
                return Err(invalid());
            }
            let data = self.element(position, SEEK_HEAD).await?;
            for seek in children(&data)?
                .into_iter()
                .filter(|entry| entry.id == 0x4dbb)
            {
                let fields = children(seek.data)?;
                let id = field(&fields, 0x53ab)?
                    .map(unsigned)
                    .transpose()?
                    .ok_or_else(invalid)?;
                let offset = field(&fields, 0x53ac)?
                    .map(unsigned)
                    .transpose()?
                    .ok_or_else(invalid)?;
                let absolute = segment
                    .body
                    .checked_add(offset)
                    .filter(|p| *p < segment.end)
                    .ok_or_else(invalid)?;
                if id == SEEK_HEAD {
                    seek_heads.push(absolute);
                } else {
                    if let Some(previous) = positions.insert(id, absolute) {
                        if [INFO, TRACKS, CUES].contains(&id) && previous != absolute {
                            return Err(invalid());
                        }
                        if previous != absolute {
                            duplicates.insert(id);
                        }
                    }
                }
            }
        }
        Ok(Some(Document {
            ebml_end: ebml.end,
            segment,
            positions,
            duplicates,
            first_cluster,
        }))
    }
}
