//! Repository password file (docs/design.md §8).
//!
//! `dpapi`: a `CryptProtectData` blob, machine scope, no entropy (Windows only). `plain`:
//! a restic-compatible password file. Writing goes through a temp file that already
//! has the restrictive ACL (Windows) or mode 0600 (Unix) and is then renamed into place.

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::config::PasswordFormat;
use crate::platform;

pub fn load(path: &Path, format: PasswordFormat) -> Result<Vec<u8>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading password file {}", path.display()))?;
    let password = match format {
        PasswordFormat::Plain => {
            let decoded = decode_plain(&bytes)?;
            trim_plain(&decoded).to_vec()
        }
        PasswordFormat::Dpapi => {
            let text = platform::unprotect(&bytes)
                .with_context(|| format!("decrypting password file {}", path.display()))?;
            String::from_utf8(text)
                .context("password is not UTF-8")?
                .lines()
                .next()
                .unwrap_or("")
                .as_bytes()
                .to_vec()
        }
    };
    if password.is_empty() {
        bail!("password file {} is empty", path.display());
    }
    Ok(password)
}

/// Strip the UTF-8 BOM or decode BOM-marked UTF-16. Unmarked bytes pass through.
fn decode_plain(bytes: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    if let Some(bytes) = bytes.strip_prefix(b"\xef\xbb\xbf") {
        return Ok(bytes.into());
    }
    if let Some(bytes) = bytes.strip_prefix(b"\xff\xfe") {
        return Ok(decode_utf16(bytes, true)?.into_bytes().into());
    }
    if let Some(bytes) = bytes.strip_prefix(b"\xfe\xff") {
        return Ok(decode_utf16(bytes, false)?.into_bytes().into());
    }
    Ok(bytes.into())
}

/// Match Go's strings.TrimSpace: invalid UTF-8 stops trimming at either end.
fn trim_plain(bytes: &[u8]) -> &[u8] {
    let Some(first) = bytes.utf8_chunks().next() else {
        return bytes;
    };
    let start = first.valid().len() - first.valid().trim_start().len();
    let bytes = &bytes[start..];
    let Some(last) = bytes.utf8_chunks().last() else {
        return bytes;
    };
    if !last.invalid().is_empty() {
        return bytes;
    }
    let trailing = last.valid().len() - last.valid().trim_end().len();
    &bytes[..bytes.len() - trailing]
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<String> {
    if bytes.len() % 2 != 0 {
        bail!("password file has an incomplete UTF-16 code unit");
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let units = pairs
        .iter()
        .map(|&pair| {
            if little_endian {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        })
        .collect::<Vec<_>>();
    Ok(std::char::decode_utf16(units)
        .map(|decoded| decoded.unwrap_or(std::char::REPLACEMENT_CHARACTER))
        .collect())
}

pub fn store(path: &Path, format: PasswordFormat, password: &str) -> Result<()> {
    if password.is_empty() {
        bail!("empty password");
    }
    let data = match format {
        PasswordFormat::Plain => format!("{password}\n").into_bytes(),
        PasswordFormat::Dpapi => platform::protect(password.as_bytes())?,
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    platform::create_private_dir_all(dir)
        .with_context(|| format!("creating password directory {}", dir.display()))?;
    let tmp = loop {
        let tmp = dir.join(format!(".hodd-password.tmp-{}", uuid::Uuid::new_v4()));
        match platform::write_private(&tmp, &data) {
            Ok(()) => break tmp,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("writing {}", tmp.display()));
            }
        }
    };
    if let Err(e) = std::fs::rename(&tmp, path) {
        _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("syncing password directory {}", dir.display()))?;
    Ok(())
}

/// Reads one line from stdin, hiding input when stdin is a console or terminal.
pub fn read_new() -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let guard = if tty {
        let guard = platform::echo_off().context("disabling terminal echo")?;
        // A failed prompt write returns the error; dropping `guard` restores echo.
        let mut err = std::io::stderr().lock();
        err.write_all(b"repository password: ")
            .and_then(|()| err.flush())
            .context("writing the password prompt")?;
        drop(err);
        Some(guard)
    } else {
        None
    };
    let mut line = String::new();
    let r = stdin.lock().read_line(&mut line);
    // Restore terminal echo before ending the interactive stderr prompt. The newline
    // belongs to the prompt, so a log prefix here would interrupt the terminal interaction.
    #[allow(clippy::drop_non_drop)]
    drop(guard);
    if tty {
        _ = writeln!(std::io::stderr().lock());
    }
    r.context("reading password")?;
    let p = line.trim_end_matches(['\r', '\n']).to_string();
    if p.is_empty() {
        bail!("empty password");
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new").join("nested").join("pw");
        // `store` creates the missing parent directories.
        store(&p, PasswordFormat::Plain, "s3cret").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"s3cret"
        );
        // A temp file named the old pid-based way must not be clobbered by a later store.
        let stale_tmp = p
            .parent()
            .unwrap()
            .join(format!(".pw.tmp-{}", std::process::id()));
        std::fs::write(&stale_tmp, b"left by earlier run").unwrap();
        store(&p, PasswordFormat::Plain, "other").unwrap();
        assert_eq!(std::fs::read(&stale_tmp).unwrap(), b"left by earlier run");
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"other"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn plain_password_matches_restic_text_file_semantics() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        std::fs::write(&p, b"\xef\xbb\xbf \tsecret\r\n").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"secret"
        );

        std::fs::write(&p, b" first line\nsecond line ").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"first line\nsecond line"
        );

        std::fs::write(
            &p,
            [
                0xff, 0xfe, b's', 0, b'e', 0, b'c', 0, b'r', 0, b'e', 0, b't', 0,
            ],
        )
        .unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"secret"
        );
    }

    #[test]
    fn plain_password_preserves_invalid_utf8_after_trimming() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        std::fs::write(&p, b"\t\xc2\xa0\xff secret \xfe\xe3\x80\x80\r\n").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"\xff secret \xfe"
        );

        std::fs::write(&p, b"\xef\xbb\xbf\t\xf0\x9f ").unwrap();
        assert_eq!(
            load(&p, PasswordFormat::Plain).unwrap().as_slice(),
            b"\xf0\x9f"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn dpapi_needs_windows() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("pw");
        std::fs::write(&p, b"x").unwrap();
        assert!(load(&p, PasswordFormat::Dpapi).is_err());
    }
}
