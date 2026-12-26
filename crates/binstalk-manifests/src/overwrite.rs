use std::{
    fs::File,
    io::{self, Seek, SeekFrom, Write},
};

/// Replace what is in `file`. If the disk is full, it stays as it was, rather than being
/// left half overwritten, which no one could parse.
///
/// Not done by renaming another file to it, as this one is what other processes lock.
pub(crate) fn overwrite(file: &mut File, content: &[u8]) -> io::Result<()> {
    let old_len = file.metadata()?.len();
    let overwritten = content.len().min(old_len.try_into().unwrap_or(usize::MAX));

    let (start, end) = content.split_at(overwritten);
    let len = content.len().try_into().unwrap();

    // First, as this needs more space. The start is written there too, as overwriting
    // needs as much space on a copy-on-write filesystem, such as btrfs.
    file.seek(SeekFrom::Start(old_len))?;
    if let Err(err) = file
        .write_all(end)
        .and_then(|()| file.write_all(start))
        .and_then(|()| file.set_len(len))
    {
        let _ = file.set_len(old_len);
        return Err(err);
    }

    file.rewind()?;
    file.write_all(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn content(file: &mut File) -> Vec<u8> {
        let mut content = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut content).unwrap();
        content
    }

    #[test]
    fn content_is_replaced() {
        let mut file = tempfile::tempfile().unwrap();
        for new in ["old", "longer", "same_l", "short", ""] {
            overwrite(&mut file, new.as_bytes()).unwrap();
            assert_eq!(content(&mut file), new.as_bytes());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn content_is_kept_if_there_is_no_space() {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};

        let mut file: File = memfd_create("full", MemfdFlags::ALLOW_SEALING)
            .unwrap()
            .into();
        // Several pages, as only those past the end can't be written.
        let old = [b'a'; 3 << 14];
        overwrite(&mut file, &old).unwrap();
        fcntl_add_seals(&file, SealFlags::GROW).unwrap();

        overwrite(&mut file, &[b'b'; 4 << 14]).unwrap_err();
        assert!(content(&mut file) == old);
    }
}
