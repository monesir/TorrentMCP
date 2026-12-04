//! Read visibility intervals from an explicitly selected Blu-ray SUP file.
use std::{fs::File, io::Read, path::Path};

pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CUES: usize = 10_000;

pub(super) fn is_sup(path: &Path) -> bool {
    path.extension()
        .and_then(|part| part.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("sup"))
}

pub(super) fn prepare(path: &Path, output: &Path) -> Result<(), &'static str> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut data))
        .map_err(|_| "Could not read the selected SUP file")?;
    if data.len() as u64 > MAX_BYTES {
        return Err("SUP reference exceeds 64 MiB");
    }
    let timed = intervals(&data)?;
    if timed.len() < 12 {
        return Err("SUP reference contains fewer than 12 complete display intervals");
    }
    let mut srt = String::new();
    for (index, (start, end)) in timed.into_iter().enumerate() {
        use std::fmt::Write as _;
        writeln!(
            srt,
            "{}\n{} --> {}\nPGS timing reference\n",
            index + 1,
            timestamp(start),
            timestamp(end),
        )
        .expect("writing to a string cannot fail");
    }
    std::fs::write(output, srt).map_err(|_| "Could not stage the PGS timing reference")
}

fn timestamp(ticks: u32) -> String {
    let millis = (u64::from(ticks) + 45) / 90;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        millis / 3_600_000,
        millis / 60_000 % 60,
        millis / 1_000 % 60,
        millis % 1_000
    )
}

fn intervals(mut data: &[u8]) -> Result<Vec<(u32, u32)>, &'static str> {
    let invalid = "Malformed SUP reference";
    let mut cues = Vec::new();
    let mut visible_since = None;
    let mut prior_pts = 0;
    while !data.is_empty() {
        let header = data
            .get(..13)
            .filter(|header| header.starts_with(b"PG"))
            .ok_or(invalid)?;
        let length = u16::from_be_bytes([header[11], header[12]]) as usize;
        let payload = data.get(13..13 + length).ok_or(invalid)?;
        data = &data[13 + length..];
        if header[10] != 0x16 {
            continue;
        }
        let objects = *payload.get(10).ok_or(invalid)? as usize;
        if payload.len() < 11 + objects * 8 {
            return Err(invalid);
        }
        let pts = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
        if pts < prior_pts {
            return Err("SUP reference has non-monotonic composition timestamps");
        }
        prior_pts = pts;
        if objects > 0 {
            visible_since.get_or_insert(pts);
        } else if let Some(start) = visible_since.take() {
            let duration = pts - start;
            if (90..=120 * 90_000).contains(&duration) {
                cues.push((start, pts));
                if cues.len() > MAX_CUES {
                    return Err("SUP reference contains too many display intervals");
                }
            }
        }
    }
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composition(pts: u32, objects: u8) -> Vec<u8> {
        let mut packet = b"PG".to_vec();
        packet.extend(pts.to_be_bytes());
        packet.extend([0; 4]);
        packet.push(0x16);
        let len = 11 + u16::from(objects) * 8;
        packet.extend(len.to_be_bytes());
        packet.extend([0; 10]);
        packet.push(objects);
        packet.resize(13 + len as usize, 0);
        packet
    }

    #[test]
    fn only_complete_visibility_intervals_are_used() {
        let mut data = composition(90_000, 1);
        data.extend(composition(135_000, 1));
        data.extend(composition(180_000, 0));
        data.extend(composition(270_000, 1));
        assert_eq!(intervals(&data).unwrap(), vec![(90_000, 180_000)]);
        assert_eq!(timestamp(180_000), "00:00:02,000");
        assert!(intervals(&data[..data.len() - 1]).is_err());
    }
}
