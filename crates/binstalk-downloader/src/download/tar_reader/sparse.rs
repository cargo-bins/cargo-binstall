//! GNU sparse files in the pax 1.0 format: their pax records, and the map at
//! the start of their data, of the data regions stored after it. Holes
//! between the regions are read as zeros.

use std::sync::Arc;

use binstalk_types::{
    errors::{Result, bail},
    message,
};
use tar_framing::{
    BLOCK_SIZE, DEFAULT_MAX_PAX_EXTENSION_SIZE, PaxKind, PaxRecord, PaxState, PaxValue,
    logical::MemberPayload,
};
use tokio::io::AsyncRead;
use winnow::{
    ModalResult, Parser, Partial,
    ascii::dec_uint,
    combinator::{repeat, terminated},
    error::ErrMode,
};

use super::CHUNK;

/// A data region of a sparse file: where it is in the file, and its length.
#[derive(Clone, Copy, Debug)]
pub(super) struct Region {
    pub(super) offset: u64,
    pub(super) len: u64,
}

/// What the pax records of a member say of it as a GNU sparse file.
pub(super) struct Sparse {
    pub(super) real_size: u64,
    pub(super) name: Option<Arc<[u8]>>,
}

/// Check the pax records of a member, and read the GNU sparse ones.
pub(super) fn check_pax_records(state: &PaxState<'_>, position: u64) -> Result<Option<Sparse>> {
    let (mut major, mut minor, mut real_size, mut name) = (None, None, None, None);

    for extension in state.extensions() {
        let local = extension.kind == PaxKind::Local;
        for record in extension.records() {
            match record {
                PaxRecord::Vendor {
                    vendor,
                    name: key,
                    value,
                } if &**vendor == "GNU" => {
                    let (true, PaxValue::Value(value)) = (local, value) else {
                        bail!(message!(
                            "at byte {position}: pax record GNU.{key} is global or empty"
                        ));
                    };
                    let field = match &**key {
                        "sparse.major" => &mut major,
                        "sparse.minor" => &mut minor,
                        "sparse.realsize" => &mut real_size,
                        "sparse.name" => &mut name,
                        _ => bail!(message!(
                            "at byte {position}: pax record GNU.{key} is not supported, of GNU sparse files only the pax 1.0 format is"
                        )),
                    };
                    *field = Some(Arc::clone(value));
                }
                // Only `GNU.*` records change how data is read, so others,
                // such as the xattrs bsdtar writes as `LIBARCHIVE.*` and
                // `SCHILY.*`, are ignored, as tar implementations do.
                PaxRecord::Vendor { .. } => {}
                // Tar implementations disagree on which of these wins.
                PaxRecord::Path(_) if name.is_some() => bail!(message!(
                    "at byte {position}: a pax path record follows GNU.sparse.name"
                )),
                PaxRecord::Size(_) if real_size.is_some() => bail!(message!(
                    "at byte {position}: a pax size record follows GNU.sparse.realsize"
                )),
                // Tar implementations disagree on which members these apply to.
                PaxRecord::Path(_) | PaxRecord::LinkPath(_) | PaxRecord::Size(_) if !local => {
                    bail!(message!(
                        "at byte {position}: a global pax header sets a path, link path or size"
                    ))
                }
                _ => {}
            }
        }
    }

    if (&major, &minor, &real_size, &name) == (&None, &None, &None, &None) {
        return Ok(None);
    }
    if major.as_deref() != Some(b"1") || minor.as_deref() != Some(b"0") {
        bail!(message!(
            "at byte {position}: of GNU sparse files only the pax 1.0 format is supported"
        ));
    }
    let Some(real_size) = real_size.and_then(|size| dec_uint::<_, u64, ()>.parse(&*size).ok())
    else {
        bail!(message!(
            "at byte {position}: GNU.sparse.realsize is missing or not a decimal number"
        ));
    };
    if name.as_deref().is_some_and(|name| name.contains(&0)) {
        bail!(message!("at byte {position}: GNU.sparse.name holds a NUL"));
    }
    Ok(Some(Sparse { real_size, name }))
}

/// Read the map at the start of the payload, of `stored` bytes, of a pax 1.0
/// sparse file, into `buffer`, with the data that follows it in the chunks
/// read: its data regions, and where in `buffer` the data starts. The
/// regions are stored back to back after the map.
pub(super) async fn read_sparse_map<R: AsyncRead + Unpin>(
    payload: &mut MemberPayload<'_, R>,
    buffer: &mut Vec<u8>,
    position: u64,
    stored: u64,
    real_size: u64,
) -> Result<(Vec<Region>, usize)> {
    let invalid = |what| message!("at byte {position}: invalid GNU sparse map: {what}");
    let mut chunk = Vec::new();
    loop {
        // Bounded like a pax header, which holds the map in the other formats.
        if buffer.len() as u64 >= DEFAULT_MAX_PAX_EXTENSION_SIZE {
            bail!(invalid("too long"));
        }
        if !payload.next_chunk(&mut chunk, CHUNK as usize).await? {
            bail!(invalid("truncated"));
        }
        buffer.extend_from_slice(&chunk);

        let mut input = Partial::new(&buffer[..]);
        let regions = match sparse_map.parse_next(&mut input) {
            Ok(regions) => regions,
            Err(ErrMode::Incomplete(_)) => continue,
            Err(_) => bail!(invalid("not one number a line")),
        };
        // It ends with NULs to the end of its block.
        let map = buffer.len() - input.len();
        let start = map.next_multiple_of(BLOCK_SIZE);
        match buffer.get(map..start) {
            Some(padding) if padding.iter().all(|&byte| byte == 0) => {}
            Some(_) => bail!(invalid("not padded with NULs")),
            None => bail!(invalid("truncated")),
        }
        check_regions(&regions, stored - start as u64, real_size).map_err(invalid)?;
        return Ok((regions, start));
    }
}

/// A pax 1.0 sparse map: decimal numbers, a line each, the number of data
/// regions, then the offset and length of each.
fn sparse_map(input: &mut Partial<&[u8]>) -> ModalResult<Vec<Region>> {
    fn number(input: &mut Partial<&[u8]>) -> ModalResult<u64> {
        terminated(dec_uint, b'\n').parse_next(input)
    }
    let count = number
        .verify_map(|count| usize::try_from(count).ok())
        .parse_next(input)?;
    repeat(
        count,
        (number, number).map(|(offset, len)| Region { offset, len }),
    )
    .parse_next(input)
}

/// Check that the data regions of a sparse file are in order, don't overlap
/// and are the `stored` bytes of data, and that the last one ends at the end
/// of the file, as GNU tar makes the file only as long as it. Every one
/// before the last must fill whole blocks: GNU tar reads each from a new
/// block, others back to back.
fn check_regions(regions: &[Region], stored: u64, real_size: u64) -> Result<(), &'static str> {
    // As GNU tar, Go and Python do.
    if real_size > i64::MAX as u64 {
        return Err("file size larger than the largest signed 64-bit number");
    }
    let (mut end, mut total, mut partial_block) = (0, 0, false);
    for region in regions {
        if region.len > 0 {
            if partial_block {
                return Err("a data region follows one that ends within a block");
            }
            partial_block = region.len % BLOCK_SIZE as u64 != 0;
        }
        if region.offset < end {
            return Err("data regions out of order or overlapping");
        }
        end = region
            .offset
            .checked_add(region.len)
            .filter(|&end| end <= real_size)
            .ok_or("a data region past the end of the file")?;
        // Can't overflow: the regions are within `real_size`, and apart.
        total += region.len;
    }
    if total != stored {
        Err("data regions not the data stored")
    } else if end != real_size {
        Err("the last data region does not end the file")
    } else {
        Ok(())
    }
}
