//! NTFS extended attributes for fixtures. The record format is portable, so that it is tested
//! on Linux.

use std::io;

/// The fixed part of `FILE_FULL_EA_INFORMATION`, before the name.
const HEADER_LEN: usize = 8;

/// `FILE_FULL_EA_INFORMATION` records. Each starts at a multiple of four bytes.
fn encode(attributes: &[(&str, &[u8])]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for (index, (name, value)) in attributes.iter().enumerate() {
        let len = HEADER_LEN + name.len() + 1 + value.len();
        let next = if index + 1 == attributes.len() {
            0
        } else {
            len.next_multiple_of(4)
        };
        let end = out.len() + next.max(len);
        out.extend(u32::try_from(next).map_err(io::Error::other)?.to_le_bytes());
        out.push(0);
        out.push(u8::try_from(name.len()).map_err(io::Error::other)?);
        out.extend(
            u16::try_from(value.len())
                .map_err(io::Error::other)?
                .to_le_bytes(),
        );
        out.extend(name.as_bytes());
        out.push(0);
        out.extend(*value);
        out.resize(end, 0);
    }
    Ok(out)
}

/// The value in the first record, if that record is whole and has the name.
fn first_value<'a>(records: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let name_len = usize::from(*records.get(5)?);
    let value_len = usize::from(u16::from_le_bytes([*records.get(6)?, *records.get(7)?]));
    let value_at = HEADER_LEN + name_len + 1;
    if records.get(HEADER_LEN..HEADER_LEN + name_len)? != name.as_bytes() {
        return None;
    }
    records.get(value_at..value_at + value_len)
}

#[cfg(windows)]
pub use windows::{get, set};

#[cfg(windows)]
mod windows {
    use std::fs::OpenOptions;
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Wdk::Storage::FileSystem::{NtQueryEaFile, NtSetEaFile};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_EA, FILE_WRITE_EA,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    const VALUE_BUFFER_WORDS: usize = 1024;

    /// The bytes in words, for calls that need them aligned.
    fn aligned(bytes: &[u8]) -> Vec<u32> {
        bytes
            .chunks(4)
            .map(|chunk| {
                let mut word = [0; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                u32::from_ne_bytes(word)
            })
            .collect()
    }

    fn check(call: &str, status: i32) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!("{call} returned {status:#010x}")))
        }
    }

    /// Sets the attributes on a file or directory. NTFS stores names in upper case.
    ///
    /// # Errors
    ///
    /// Returns an error if a name or value is too long, or if Windows refuses the call.
    pub fn set(path: &Path, attributes: &[(&str, &[u8])]) -> io::Result<()> {
        let bytes = super::encode(attributes)?;
        let len = u32::try_from(bytes.len()).map_err(io::Error::other)?;
        let buf = aligned(&bytes);
        let file = OpenOptions::new()
            .access_mode(FILE_WRITE_EA)
            // A directory is not opened without it.
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut iosb = IO_STATUS_BLOCK::default();
        // SAFETY: file is live, iosb is writable, and buf is aligned and readable for len.
        check("NtSetEaFile", unsafe {
            NtSetEaFile(
                file.as_raw_handle(),
                &raw mut iosb,
                buf.as_ptr().cast(),
                len,
            )
        })
    }

    /// The value of the attribute `name`, asked for by that name, or `None` without one.
    /// Windows answers for a missing attribute with an empty value.
    ///
    /// # Errors
    ///
    /// Returns an error if Windows refuses the call, also for a file without any attribute.
    pub fn get(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
        // FILE_GET_EA_INFORMATION.
        let mut list = vec![0; 4];
        list.push(u8::try_from(name.len()).map_err(io::Error::other)?);
        list.extend(name.as_bytes());
        list.push(0);
        let list_len = u32::try_from(list.len()).map_err(io::Error::other)?;
        let list = aligned(&list);

        let file = OpenOptions::new()
            .access_mode(FILE_READ_EA)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut buf = [0u32; VALUE_BUFFER_WORDS];
        let buf_len = u32::try_from(size_of_val(&buf)).map_err(io::Error::other)?;
        let mut iosb = IO_STATUS_BLOCK::default();
        // SAFETY: file is live, iosb and buf are writable, and list is aligned and readable,
        // each for the length given.
        check("NtQueryEaFile", unsafe {
            NtQueryEaFile(
                file.as_raw_handle(),
                &raw mut iosb,
                buf.as_mut_ptr().cast(),
                buf_len,
                1,
                list.as_ptr().cast(),
                list_len,
                std::ptr::null(),
                1,
            )
        })?;
        let bytes: Vec<u8> = buf.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let written = bytes.get(..iosb.Information).unwrap_or_default();
        Ok(super::first_value(written, name)
            .filter(|value| !value.is_empty())
            .map(<[u8]>::to_vec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_padded_up_to_the_last() -> io::Result<()> {
        let large = [0x5a; 1536];
        let bytes = encode(&[("ONE", b"B"), ("BIG", &large)])?;
        assert_eq!(&bytes[..16], b"\x10\0\0\0\0\x03\x01\0ONE\0B\0\0\0");
        assert_eq!(&bytes[16..28], b"\0\0\0\0\0\x03\0\x06BIG\0");
        assert_eq!(bytes[28..], large);
        assert!(encode(&[(&"N".repeat(256), b"value")]).is_err());
        Ok(())
    }

    #[test]
    fn a_value_is_read_only_from_a_whole_record_of_that_name() -> io::Result<()> {
        let bytes = encode(&[("NAME", b"value")])?;
        assert_eq!(first_value(&bytes, "NAME"), Some(&b"value"[..]));
        assert_eq!(first_value(&bytes, "OTHER"), None);
        for end in 0..bytes.len() {
            assert_eq!(first_value(&bytes[..end], "NAME"), None, "{end}");
        }
        Ok(())
    }
}
