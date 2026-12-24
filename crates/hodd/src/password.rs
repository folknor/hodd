//! The repository password file and the HTTP password file, which share one format and
//! one treatment.
//!
//! `dpapi`: a `CryptProtectData` blob, machine scope, no entropy (Windows only). `plain`:
//! a restic-compatible password file. Writing goes through a temp file that already
//! has the restrictive ACL (Windows) or mode 0600 (Unix) and is then renamed into place.
//! With machine-scope DPAPI, any local account that can read the blob can decrypt it.
//! The ACL is the security boundary. Machine scope lets an administrator provision the
//! file for a task that runs as SYSTEM.

use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use hodd_repo::durable::{ReplaceError, TempFile, remove_leftovers};
use zeroize::Zeroizing;

use crate::config::PasswordFormat;
use crate::platform;

pub fn load(path: &Path, format: PasswordFormat) -> Result<Zeroizing<Vec<u8>>> {
    let bytes =
        read_file(path).with_context(|| format!("reading password file {}", path.display()))?;
    let password = Zeroizing::new(match format {
        PasswordFormat::Plain => {
            if let Some(bytes) = bytes.strip_prefix(b"\xff\xfe") {
                trim_password(decode_utf16(bytes, true)?.as_bytes()).to_vec()
            } else if let Some(bytes) = bytes.strip_prefix(b"\xfe\xff") {
                trim_password(decode_utf16(bytes, false)?.as_bytes()).to_vec()
            } else {
                normalize_utf8_password(&bytes).to_vec()
            }
        }
        PasswordFormat::Dpapi => {
            let text = platform::unprotect(&bytes)
                .with_context(|| format!("decrypting password file {}", path.display()))?;
            std::str::from_utf8(&text).context("password is not UTF-8")?;
            normalize_utf8_password(&text).to_vec()
        }
    });
    if password.is_empty() {
        bail!("password file {} is empty", path.display());
    }
    Ok(password)
}

/// Reads the whole file, uncapped: it is provisioned by the administrator, and hodd
/// bounds only what the repository server sends.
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

fn normalize_utf8_password(bytes: &[u8]) -> &[u8] {
    trim_password(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

/// Match Go's strings.TrimSpace: invalid UTF-8 stops trimming at either end.
fn trim_password(bytes: &[u8]) -> &[u8] {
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

fn validate_new_password(password: &str) -> Result<()> {
    if password.is_empty() {
        bail!("empty password");
    }
    // Preserve the operator's exact password when they put it in a restic password file.
    if normalize_utf8_password(password.as_bytes()) != password.as_bytes() {
        bail!("password must not have surrounding whitespace or begin with a UTF-8 BOM");
    }
    Ok(())
}

pub fn store(path: &Path, format: PasswordFormat, password: &str) -> Result<()> {
    validate_new_password(password)?;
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
    let name = path
        .file_name()
        .with_context(|| format!("password file {} has no file name", path.display()))?;
    platform::create_private_dir_all(dir)
        .with_context(|| format!("creating password directory {}", dir.display()))?;
    // Held until this function returns, past the temporary's cleanup, so a temporary
    // seen under it has no live writer: a crashed store's copy of the secret is removed
    // by the next one.
    let _lock = platform::lock_private(&dir.join(LOCK_NAME))?;
    // Retry the chain even for existing directories, which a previous store could
    // have left unsynced. The final rename covers the password entry itself. On
    // Windows crash durability requires an already durable directory path.
    hodd_repo::durable::sync_up_to(dir, None)
        .with_context(|| format!("syncing the password directory path {}", dir.display()))?;
    remove_leftovers(dir, TEMP_PREFIX);
    let mut tmp = TempFile::create_with(dir, TEMP_PREFIX, &platform::create_private)?;
    if let Err(e) = tmp.write_all(&data) {
        let e = anyhow::Error::new(e).context(format!("writing {}", tmp.path().display()));
        return Err(match tmp.discard() {
            Ok(()) => e,
            Err(cleanup) => e.context(format!("also failed: {cleanup}")),
        });
    }
    match tmp.replace_durably(name) {
        Ok(()) => Ok(()),
        Err(ReplaceError::NotPublished(e)) => {
            Err(e).with_context(|| format!("replacing {}", path.display()))
        }
        Err(ReplaceError::NotDurable(e)) => Err(e).with_context(|| {
            format!(
                "the new password is already in {}, but whether it survives a crash is unconfirmed",
                path.display()
            )
        }),
    }
}

/// The password directory's store lock, in the namespace `state::RESERVED_PREFIX`
/// reserves; persistent, never removed.
const LOCK_NAME: &str = ".hodd-password.lock";
/// In the same namespace; swept under [`LOCK_NAME`].
const TEMP_PREFIX: &str = ".hodd-password.tmp-";

/// Reads one line from stdin, hiding input when stdin is a console or terminal, where
/// `label` names the password asked for.
pub fn read_new(label: &str) -> Result<Zeroizing<String>> {
    use std::io::{IsTerminal, Write};
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let guard = if tty {
        let guard = platform::echo_off().context("disabling terminal echo")?;
        // A failed prompt write returns the error; dropping `guard` restores echo.
        let mut err = std::io::stderr().lock();
        write!(err, "{label}: ")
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
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    // `from_utf8` takes over the allocation; the error path hands it back to be wiped.
    match String::from_utf8(std::mem::take(&mut *line)) {
        Ok(text) => {
            let text = Zeroizing::new(text);
            validate_new_password(&text)?;
            Ok(text)
        }
        Err(e) => {
            drop(Zeroizing::new(e.into_bytes()));
            bail!("password is not UTF-8")
        }
    }
}

/// Reads up to and including the first newline. Input that arrived with that line but
/// goes on after it is an error, which catches a password of several lines piped whole.
/// It does not wait for more input to find out: a console that looks like a pipe never
/// ends its input. Growth copies into a new zeroizing
/// buffer and drops the old one, so no unwiped copy is left behind. Uncapped on purpose,
/// as is the password file read: hodd bounds what the repository server sends, not what
/// the administrator invoking it supplies.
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
        let surplus = available.len() > take;
        input.consume(take);
        if done {
            if surplus {
                return Err(std::io::Error::other(
                    "more than one line of input; a password must be a single line",
                ));
            }
            return Ok(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_roundtrip() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("new").join("nested").join("pw");
        // `store` creates the missing parent directories.
        store(&p, PasswordFormat::Plain, "s3cret")?;
        assert_eq!(load(&p, PasswordFormat::Plain)?.as_slice(), b"s3cret");
        // A crashed store's copy of the secret is swept by the next store.
        let crashed = p
            .parent()
            .context("has parent")?
            .join(format!("{TEMP_PREFIX}0123456789abcdef0123456789abcdef"));
        std::fs::write(&crashed, b"s3cret\n")?;
        store(&p, PasswordFormat::Plain, "other")?;
        assert!(!crashed.exists());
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
    fn a_password_of_several_lines_is_refused() -> anyhow::Result<()> {
        assert_eq!(
            read_line_zeroizing(&mut &b"secret\r\n"[..])?.as_slice(),
            b"secret\r\n"
        );
        assert_eq!(
            read_line_zeroizing(&mut &b"secret"[..])?.as_slice(),
            b"secret"
        );
        assert!(read_line_zeroizing(&mut &b"first\nsecond\n"[..]).is_err());
        // Later input is not waited for, so it goes unseen.
        let mut split = std::io::Read::chain(&b"first\n"[..], &b"second\n"[..]);
        assert_eq!(read_line_zeroizing(&mut split)?.as_slice(), b"first\n");
        Ok(())
    }

    #[test]
    fn store_rejects_passwords_restic_would_change() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let dir = d.path().join("missing");
        let path = dir.join("pw");
        for format in [PasswordFormat::Plain, PasswordFormat::Dpapi] {
            for password in [
                "",
                " \t",
                " secret",
                "secret\t",
                "secret\u{00a0}",
                "\u{feff}secret",
            ] {
                let err = store(&path, format, password)
                    .err()
                    .context("store must reject this password")?;
                let expected = if password.is_empty() {
                    "empty password"
                } else {
                    "password must not have surrounding whitespace or begin with a UTF-8 BOM"
                };
                assert_eq!(err.to_string(), expected);
            }
        }
        assert!(!dir.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_password_trims_edges_and_preserves_interior_newlines() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let path = d.path().join("pw");
        std::fs::write(&path, platform::protect(b" first line\nsecond line\r\n")?)?;
        assert_eq!(
            load(&path, PasswordFormat::Dpapi)?.as_slice(),
            b"first line\nsecond line"
        );

        store(&path, PasswordFormat::Dpapi, "first line\nsecond line")?;
        assert_eq!(
            load(&path, PasswordFormat::Dpapi)?.as_slice(),
            b"first line\nsecond line"
        );
        Ok(())
    }

    #[test]
    fn concurrent_store_fails_fast() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("pw");
        let held = platform::lock_private(&d.path().join(LOCK_NAME))?;
        let err = store(&p, PasswordFormat::Plain, "s3cret")
            .err()
            .context("store must fail")?;
        assert!(
            format!("{err:#}").contains("held by another writer"),
            "{err:#}"
        );
        assert!(!p.exists());
        drop(held);
        store(&p, PasswordFormat::Plain, "s3cret")?;
        Ok(())
    }

    #[test]
    fn plain_password_trims_bom_and_whitespace_and_keeps_lines() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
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

    // Each fixture runs separately so its stock restic key derivations have their own
    // test deadline.
    macro_rules! restic_password_case {
        ($name:ident, $contents:expr, $expected:expr) => {
            #[test]
            #[cfg_attr(
                not(all(target_os = "linux", target_arch = "x86_64")),
                ignore = "stock restic interop assets are pinned for Linux x86_64 only"
            )]
            fn $name() -> anyhow::Result<()> {
                check_stock_restic_password($contents, $expected)
            }
        };
    }

    restic_password_case!(
        restic_password_utf8_bom,
        b"\xef\xbb\xbf \tsecret\r\n",
        b"secret"
    );
    restic_password_case!(
        restic_password_utf16le,
        &[
            0xff, 0xfe, b's', 0, b'e', 0, b'c', 0, b'r', 0, b'e', 0, b't', 0
        ],
        b"secret"
    );
    restic_password_case!(
        restic_password_unicode_space,
        b"\xc2\xa0\xe3\x80\x80secret\xc2\xa0\xe3\x80\x80\n",
        b"secret"
    );
    restic_password_case!(
        restic_password_multiline,
        b" first line\nsecond line ",
        b"first line\nsecond line"
    );
    restic_password_case!(
        restic_password_invalid_utf8,
        b"\t\xc2\xa0\xff secret \xfe\xe3\x80\x80\r\n",
        b"\xff secret \xfe"
    );
    restic_password_case!(
        restic_password_invalid_utf8_after_bom,
        b"\xef\xbb\xbf\t\xf0\x9f ",
        b"\xf0\x9f"
    );

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fn check_stock_restic_password(_: &[u8], _: &[u8]) -> anyhow::Result<()> {
        anyhow::bail!("stock restic interop assets are pinned for Linux x86_64 only")
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn check_stock_restic_password(contents: &[u8], expected: &[u8]) -> anyhow::Result<()> {
        use std::{
            os::unix::ffi::OsStrExt,
            process::{Command, Stdio},
        };

        let d = hodd_test_fixture::TestDir::new()?;
        let password_file = d.path().join("pw");
        let repo = d.path().join("repo");
        std::fs::write(&password_file, contents)?;

        // Let stock restic parse the password file to create its own expectation,
        // then use hodd's exact loaded bytes through RESTIC_PASSWORD.
        hodd_test_fixture::interop::Restic::new(repo.as_os_str(), password_file.clone())?
            .run(&["init"])?;
        let loaded = load(&password_file, PasswordFormat::Plain)?;
        assert_eq!(loaded.as_slice(), expected);

        let output = Command::new(hodd_test_fixture::interop::restic()?)
            .env_clear()
            .env("RESTIC_PASSWORD", std::ffi::OsStr::from_bytes(&loaded))
            .arg("--no-cache")
            .arg("--repo")
            .arg(&repo)
            .args(["cat", "config"])
            .stdin(Stdio::null())
            .output()?;
        assert!(
            output.status.success(),
            "stock restic could not open the repository with hodd's loaded password: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn plain_password_preserves_invalid_utf8_after_trimming() -> anyhow::Result<()> {
        let d = hodd_test_fixture::TestDir::new()?;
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
        let d = hodd_test_fixture::TestDir::new()?;
        let p = d.path().join("pw");
        std::fs::write(&p, b"x")?;
        assert!(load(&p, PasswordFormat::Dpapi).is_err());
        Ok(())
    }
}
