use std::io::{self, Read, Seek, SeekFrom};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Rotation {
    #[default]
    None,
    Clockwise,
    HalfTurn,
    CounterClockwise,
}

/// Reads canonical nonidentity track rotations from the first `moov` box.
/// The input cursor is not restored; callers should rewind before demuxing.
pub(crate) fn read_rotations(
    source: &mut (impl Read + Seek + ?Sized),
) -> io::Result<Vec<(u32, Rotation)>> {
    let end = source.seek(SeekFrom::End(0))?;
    let mut rotations = Vec::new();
    if let Some(movie) = find_box(source, 0, end, *b"moov")? {
        let mut offset = movie.payload;
        while let Some(track) = find_box(source, offset, movie.end, *b"trak")? {
            offset = track.end;
            if let Some(header) = find_box(source, track.payload, track.end, *b"tkhd")?
                && let Some(rotation) = track_rotation(source, header)?
            {
                rotations.push(rotation);
            }
        }
    }
    Ok(rotations)
}

struct BoxBounds {
    payload: u64,
    end: u64,
}

fn find_box(
    source: &mut (impl Read + Seek + ?Sized),
    mut offset: u64,
    parent_end: u64,
    kind: [u8; 4],
) -> io::Result<Option<BoxBounds>> {
    while offset < parent_end {
        let remaining = parent_end - offset;
        if remaining < 8 {
            return Err(invalid_box());
        }
        let mut size = [0; 4];
        let mut box_kind = [0; 4];
        source.seek(SeekFrom::Start(offset))?;
        source.read_exact(&mut size)?;
        source.read_exact(&mut box_kind)?;
        let mut header_size = 8;
        let size = match u32::from_be_bytes(size) {
            0 => remaining,
            1 => {
                header_size = 16;
                if remaining < header_size {
                    return Err(invalid_box());
                }
                let mut extended = [0; 8];
                source.read_exact(&mut extended)?;
                u64::from_be_bytes(extended)
            }
            size => u64::from(size),
        };
        if box_kind == *b"uuid" {
            header_size += 16; // User type, not part of the payload.
        }
        if size < header_size || size > remaining {
            return Err(invalid_box());
        }
        let end = offset + size;
        if box_kind == kind {
            return Ok(Some(BoxBounds {
                payload: offset + header_size,
                end,
            }));
        }
        offset = end;
    }
    Ok(None)
}

fn invalid_box() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid ISO-BMFF box bounds")
}

fn track_rotation(
    source: &mut (impl Read + Seek + ?Sized),
    header: BoxBounds,
) -> io::Result<Option<(u32, Rotation)>> {
    let payload_size = header.end - header.payload;
    if payload_size < 4 {
        return Err(invalid_box());
    }
    let mut version = [0];
    source.seek(SeekFrom::Start(header.payload))?;
    source.read_exact(&mut version)?;
    // Version 1 uses 64-bit creation/modification times and duration.
    let (id_offset, matrix_offset) = match version[0] {
        0 => (12, 40),
        1 => (20, 52),
        _ => return Ok(None),
    };
    if payload_size < matrix_offset + 36 + 8 {
        return Err(invalid_box());
    }
    let mut track_id = [0; 4];
    source.seek(SeekFrom::Start(header.payload + id_offset))?;
    source.read_exact(&mut track_id)?;
    let mut matrix = [0; 36];
    source.seek(SeekFrom::Start(header.payload + matrix_offset))?;
    source.read_exact(&mut matrix)?;
    let [a, b, u, c, d, v, _, _, w] = std::array::from_fn(|i| {
        let offset = i * 4;
        i32::from_be_bytes([
            matrix[offset],
            matrix[offset + 1],
            matrix[offset + 2],
            matrix[offset + 3],
        ])
    });
    if u != 0 || v != 0 || w != 1 << 30 {
        return Ok(None);
    }
    // Ignore x/y translation: the rotated image is positioned in its new bounds
    // by the caller. In y-down coordinates, x'=a*x+c*y, y'=b*x+d*y, so
    // b=+1 and c=-1 take the rightward axis down (clockwise).
    const ONE: i32 = 1 << 16;
    const NEG_ONE: i32 = -ONE;
    let rotation = match (a, b, c, d) {
        (0, ONE, NEG_ONE, 0) => Rotation::Clockwise,
        (NEG_ONE, 0, 0, NEG_ONE) => Rotation::HalfTurn,
        (0, NEG_ONE, ONE, 0) => Rotation::CounterClockwise,
        _ => return Ok(None),
    };
    Ok(Some((u32::from_be_bytes(track_id), rotation)))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = u32::try_from(payload.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        bytes.extend(kind);
        bytes.extend(payload);
        bytes
    }

    fn track_header(version: u8, id: u32, matrix: [i32; 9]) -> Vec<u8> {
        let mut payload = vec![0; if version == 0 { 84 } else { 96 }];
        payload[0] = version;
        let (id_offset, matrix_offset) = if version == 0 { (12, 40) } else { (20, 52) };
        payload[id_offset..id_offset + 4].copy_from_slice(&id.to_be_bytes());
        let (words, _) = payload[matrix_offset..].as_chunks_mut::<4>();
        for (bytes, word) in words.iter_mut().zip(matrix) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        boxed(b"tkhd", &payload)
    }

    #[test]
    fn reads_signed_rotations_by_track_id_from_both_header_versions() {
        let [s, w] = [65536, 1 << 30];
        let mut tracks = Vec::new();
        for (version, id, matrix) in [
            (0, 42, [0, s, 0, -s, 0, 0, s, 0, w]),
            (1, 17, [0, -s, 0, s, 0, 0, 0, s, w]),
            (1, 63, [-s, 0, 0, 0, -s, 0, s, s, w]),
            (0, 8, [s, 0, 0, 0, s, 0, 0, 0, w]),
            (0, 9, [0, 2 * s, 0, -s, 0, 0, 0, 0, w]),
            (1, 10, [0, s, 1, -s, 0, 0, 0, 0, w]),
        ] {
            tracks.extend(boxed(b"trak", &track_header(version, id, matrix)));
        }
        let mut bytes = boxed(b"mdat", &boxed(b"moov", &tracks));
        bytes.extend(boxed(b"moov", &tracks));
        bytes.extend(boxed(b"moov", &tracks));
        let mut input = Cursor::new(bytes);
        input.set_position(3);
        assert_eq!(
            read_rotations(&mut input).unwrap(),
            [
                (42, Rotation::Clockwise),
                (17, Rotation::CounterClockwise),
                (63, Rotation::HalfTurn),
            ]
        );
    }

    #[test]
    fn handles_extended_and_parent_to_end_sizes() {
        let mut track = boxed(
            b"trak",
            &track_header(0, 2, [0, 65536, 0, -65536, 0, 0, 0, 0, 1 << 30]),
        );
        track[..4].fill(0);
        let mut bytes = b"\0\0\0\x01moov".to_vec();
        bytes.extend((16 + u64::try_from(track.len()).unwrap()).to_be_bytes());
        bytes.extend(track);
        bytes.extend(boxed(b"free", &[]));
        assert_eq!(
            read_rotations(&mut Cursor::new(bytes)).unwrap(),
            [(2, Rotation::Clockwise)]
        );
    }

    #[test]
    fn rejects_boxes_that_cannot_fit_inside_their_parent() {
        for child in [
            b"\0\0\0\x07trak".as_slice(),
            b"\0\0\0\x01trak",
            b"\0\0\0\x01trak\xff\xff\xff\xff\xff\xff\xff\xff",
            b"\0\0\0\x09trak",
            b"\0\0\0\x10trak\0\0\0\x08tkhd",
        ] {
            let mut bytes = boxed(b"moov", child);
            bytes.extend(boxed(b"free", &[]));
            let err = read_rotations(&mut Cursor::new(bytes)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }
}
