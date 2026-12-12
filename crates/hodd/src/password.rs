//! Repository password file.
//!
//! `dpapi`: a `CryptProtectData` blob, machine scope, no entropy (Windows only). `plain`:
//! a restic-compatible password file. Writing goes through a temp file that already
//! has the restrictive ACL (Windows) or mode 0600 (Unix) and is then renamed into place.
//! With machine-scope DPAPI, any local account that can read the blob can decrypt it.
//! The ACL is the security boundary. Machine scope lets an administrator provision the
//! file for a task that runs as SYSTEM.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use zeroize::Zeroizing;

use crate::config::PasswordFormat;
use crate::platform;

/// Callers must take ownership of the returned bytes in a zeroizing wrapper.
pub fn load(path: &Path, format: PasswordFormat) -> Result<Vec<u8>> {
    let bytes =
        read_file(path).with_context(|| format!("reading password file {}", path.display()))?;
    let password = match format {
        PasswordFormat::Plain => {
            if let Some(bytes) = bytes.strip_prefix(b"\xff\xfe") {
                trim_plain(decode_utf16(bytes, true)?.as_bytes()).to_vec()
            } else if let Some(bytes) = bytes.strip_prefix(b"\xfe\xff") {
                trim_plain(decode_utf16(bytes, false)?.as_bytes()).to_vec()
            } else {
                trim_plain(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).to_vec()
            }
        }
        PasswordFormat::Dpapi => {
            let text = platform::unprotect(&bytes)
                .with_context(|| format!("decrypting password file {}", path.display()))?;
            std::str::from_utf8(&text)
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

fn read_file(path: &Path) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let mut file = std::fs::File::open(path)?;
    let mut chunk = Zeroizing::new([0u8; 4096]);
    let mut bytes = Zeroizing::new(Vec::new());
    loop {
        let count = match file.read(&mut chunk[..]) {
            Ok(0) => return Ok(bytes),
            Ok(count) => count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if count > bytes.capacity() - bytes.len() {
            // Replace the allocation so the old buffer is wiped before it is freed.
            let mut grown = Zeroizing::new(Vec::with_capacity(
                (bytes.len() + count).max(bytes.capacity().saturating_mul(2)),
            ));
            grown.extend_from_slice(&bytes);
            bytes = grown;
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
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

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<Zeroizing<String>> {
    if bytes.len() % 2 != 0 {
        bail!("password file has an incomplete UTF-16 code unit");
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let units = pairs.iter().map(|&pair| {
        if little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    });
    // A single code unit produces at most three UTF-8 bytes.
    let mut text = Zeroizing::new(String::with_capacity(pairs.len() * 3));
    for decoded in std::char::decode_utf16(units) {
        text.push(decoded.unwrap_or(std::char::REPLACEMENT_CHARACTER));
    }
    Ok(text)
}

pub fn store(path: &Path, format: PasswordFormat, password: &str) -> Result<()> {
    if password.is_empty() {
        bail!("empty password");
    }
    let data = match format {
        PasswordFormat::Plain => {
            let mut data = Zeroizing::new(Vec::with_capacity(password.len() + 1));
            data.extend_from_slice(password.as_bytes());
            data.push(b'\n');
            data
        }
        PasswordFormat::Dpapi => Zeroizing::new(platform::protect(password.as_bytes())?),
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    platform::create_private_dir_all(dir)
        .with_context(|| format!("creating password directory {}", dir.display()))?;
    let tmp = loop {
        #[expect(
            clippy::disallowed_methods,
            reason = "a fresh name so the temp never collides with a leftover"
        )]
        let tmp = dir.join(format!(".hodd-password.tmp-{}", uuid::Uuid::new_v4()));
        match platform::write_private(&tmp, &data) {
            Ok(()) => break tmp,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("writing {}", tmp.display()));
            }
        }
    };
    match hodd_repo::durable::replace_file(&tmp, path) {
        Ok(()) => Ok(()),
        Err(hodd_repo::durable::ReplaceError::NotPublished(e)) => {
            _ = std::fs::remove_file(&tmp);
            Err(e).with_context(|| format!("replacing {}", path.display()))
        }
        Err(hodd_repo::durable::ReplaceError::NotDurable(e)) => Err(e).with_context(|| {
            format!(
                "{} was replaced, but syncing password directory {} failed",
                path.display(),
                dir.display()
            )
        }),
    }
}

/// Reads one line from stdin, hiding input when stdin is a console or terminal.
pub fn read_new() -> Result<Zeroizing<String>> {
    use std::io::{IsTerminal, Write};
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
    let r = read_line_zeroizing(&mut stdin.lock());
    // Restore terminal echo before ending the interactive stderr prompt. The newline
    // belongs to the prompt, so a log prefix here would interrupt the terminal interaction.
    #[allow(clippy::drop_non_drop)]
    drop(guard);
    if tty {
        _ = writeln!(std::io::stderr().lock());
    }
    let mut line = r.context("reading password")?;
    while line.last().is_some_and(|&b| b == b'\r' || b == b'\n') {
        line.pop();
    }
    if line.is_empty() {
        bail!("empty password");
    }
    // `from_utf8` takes over the allocation; the error path hands it back to be wiped.
    match String::from_utf8(std::mem::take(&mut *line)) {
        Ok(text) => Ok(Zeroizing::new(text)),
        Err(e) => {
            drop(Zeroizing::new(e.into_bytes()));
            bail!("password is not UTF-8")
        }
    }
}

/// Reads up to and including the first newline. Growth copies into a new zeroizing
/// buffer and drops the old one, so no unwiped copy is left behind.
fn read_line_zeroizing(input: &mut impl std::io::BufRead) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let mut line = Zeroizing::new(Vec::with_capacity(256));
    loop {
        let available = match input.fill_buf() {
            Ok(available) => available,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            return Ok(line);
        }
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (available.len(), false),
        };
        if line.capacity() - line.len() < take {
            let mut grown = Zeroizing::new(Vec::with_capacity(
                (line.capacity() * 2).max(line.len() + take),
            ));
            grown.extend_from_slice(&line);
            line = grown;
        }
        line.extend_from_slice(&available[..take]);
        input.consume(take);
        if done {
            return Ok(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_roundtrip() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("new").join("nested").join("pw");
        // `store` creates the missing parent directories.
        store(&p, PasswordFormat::Plain, "s3cret")?;
        assert_eq!(load(&p, PasswordFormat::Plain)?.as_slice(), b"s3cret");
        // A temp file named the old pid-based way must not be clobbered by a later store.
        let stale_tmp = p
            .parent()
            .context("has parent")?
            .join(format!(".pw.tmp-{}", std::process::id()));
        std::fs::write(&stale_tmp, b"left by earlier run")?;
        store(&p, PasswordFormat::Plain, "other")?;
        assert_eq!(std::fs::read(&stale_tmp)?, b"left by earlier run");
        assert_eq!(load(&p, PasswordFormat::Plain)?.as_slice(), b"other");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn plain_password_matches_restic_text_file_semantics() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("pw");
        std::fs::write(&p, b"\xef\xbb\xbf \tsecret\r\n")?;
        assert_eq!(load(&p, PasswordFormat::Plain)?.as_slice(), b"secret");

        std::fs::write(&p, b" first line\nsecond line ")?;
        assert_eq!(
            load(&p, PasswordFormat::Plain)?.as_slice(),
            b"first line\nsecond line"
        );

        std::fs::write(
            &p,
            [
                0xff, 0xfe, b's', 0, b'e', 0, b'c', 0, b'r', 0, b'e', 0, b't', 0,
            ],
        )?;
        assert_eq!(load(&p, PasswordFormat::Plain)?.as_slice(), b"secret");
        Ok(())
    }

    #[test]
    fn plain_password_preserves_invalid_utf8_after_trimming() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("pw");
        std::fs::write(&p, b"\t\xc2\xa0\xff secret \xfe\xe3\x80\x80\r\n")?;
        assert_eq!(
            load(&p, PasswordFormat::Plain)?.as_slice(),
            b"\xff secret \xfe"
        );

        std::fs::write(&p, b"\xef\xbb\xbf\t\xf0\x9f ")?;
        assert_eq!(load(&p, PasswordFormat::Plain)?.as_slice(), b"\xf0\x9f");
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn dpapi_needs_windows() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("pw");
        std::fs::write(&p, b"x")?;
        assert!(load(&p, PasswordFormat::Dpapi).is_err());
        Ok(())
    }
}
