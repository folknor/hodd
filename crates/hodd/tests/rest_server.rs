//! Interop against a real `rest-server --append-only` with stock `restic`. On Linux x86_64,
//! runs against the release binaries in `interop-bin/` (located by
//! `hodd_test_fixture::interop`); a missing binary fails the test. Fetch them with
//! `scripts/fetch-interop-bins.sh`.

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[test]
#[ignore = "stock restic interop assets are pinned for Linux x86_64 only"]
fn stock_restic_interop_requires_linux_x86_64() {
    panic!("stock restic interop assets are pinned for Linux x86_64 only");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use std::ffi::{CString, OsString};
    use std::fs::{self, File, FileTimes, Permissions};
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::net::{Shutdown, SocketAddrV4, TcpListener, TcpStream};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, sleep};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    use anyhow::{Context, Result};
    use hodd_repo::repofile::{Metadata, Node, NodeType};
    use hodd_repo::{
        BackupDiagnostics, BackupOptions, ByteSize, ConfigOptions, KeyOptions, ReadSource,
        ReadSourceEntry, ReadSourceError, Repository, RepositoryOptions, SnapshotOptions,
        SourceStage, backends::LocalBackend,
    };
    use hodd_source::{CONTENT_NOT_CAPTURED, EXTENDED_ATTRIBUTES};
    use hodd_test_fixture::interop::{self, Restic};
    use hodd_test_fixture::{namespace, xattr};
    use serde_json::Value;
    use ureq::Agent;
    use ureq::http::StatusCode;

    struct Server {
        child: Child,
        _log_dir: hodd_test_fixture::TestDir,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            _ = self.child.kill();
            _ = self.child.wait();
        }
    }

    /// One server per test, on purpose: the runner gives every test a process of its own, so a
    /// server shared through this binary would still serve one test. The tests also differ in
    /// the server's arguments, and some change the permissions or files of its data directory.
    fn start_server(data: &Path) -> Result<(Server, String)> {
        start_server_with("http", data, &["--no-auth"])
    }

    /// A file of the loopback TLS server: `ca.pem`, the `server.pem` and `server-key.pem` it
    /// issued for 127.0.0.1, and an unrelated `other-ca.pem`. The CA keys were discarded.
    fn tls_fixture(name: &str) -> String {
        format!(
            "{}/tests/fixtures/rest-tls/{name}",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    fn start_server_with(scheme: &str, data: &Path, args: &[&str]) -> Result<(Server, String)> {
        let log_dir = hodd_test_fixture::TestDir::new()?;
        let log = log_dir.path().join("rest-server.log");
        let child = Command::new(interop::rest_server()?)
            .env_clear()
            .args(["--append-only", "--listen", "127.0.0.1:0"])
            .args(args)
            .arg("--path")
            .arg(data)
            .stderr(Stdio::from(fs::File::create_new(&log)?))
            .spawn()?;
        let mut server = Server {
            child,
            _log_dir: log_dir,
        };
        let t = Instant::now();
        loop {
            let output = fs::read_to_string(&log)?;
            if let Some(status) = server.child.try_wait()? {
                panic!("rest-server exited with {status}: {output}");
            }
            // The pinned release logs the bound address after creating the listener.
            if let Some(addr) = output
                .lines()
                .find_map(|line| line.strip_prefix("start server on "))
                .and_then(|addr| addr.parse::<SocketAddrV4>().ok())
            {
                return Ok((server, format!("rest:{scheme}://{addr}/repo/")));
            }
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "rest-server did not report its listener: {output}"
            );
            sleep(Duration::from_millis(50));
        }
    }

    fn restic(repo: &str, pw: &Path, args: &[&str]) -> Output {
        Restic::new(repo, pw)
            .and_then(|restic| restic.run(args))
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// What [`lossy_proxy`] did and does.
    #[derive(Default)]
    struct ProxyState {
        /// A reply was dropped.
        dropped: AtomicBool,
        /// Connections are closed instead of served.
        offline: AtomicBool,
    }

    /// A TCP proxy in front of `upstream` that forwards everything, except that the 200 to
    /// the first `POST /repo/snapshots/...` is swallowed and that connection closed: the server
    /// has stored the snapshot, the client never hears so. With `then_offline` the proxy
    /// serves nothing from then on, on open connections either, until the test clears
    /// [`ProxyState::offline`].
    /// Returns the proxy port and its state.
    #[expect(
        clippy::disallowed_methods,
        reason = "test proxy threads: a thread that cannot start fails the test"
    )]
    fn lossy_proxy(upstream: u16, then_offline: bool) -> (u16, Arc<ProxyState>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let port = listener.local_addr().expect("proxy address").port();
        let state = Arc::new(ProxyState::default());
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { break };
                if shared.offline.load(Ordering::SeqCst) {
                    continue;
                }
                let Ok(server) = TcpStream::connect(("127.0.0.1", upstream)) else {
                    continue;
                };
                let armed = Arc::new(AtomicBool::new(false));
                // client -> server, watching for the snapshot POST. HTTP/1.1 without
                // pipelining: once a request is seen, the next server bytes answer it.
                {
                    let (mut from, mut to) = (
                        client.try_clone().expect("clone client"),
                        server.try_clone().expect("clone server"),
                    );
                    let (armed, state) = (Arc::clone(&armed), Arc::clone(&shared));
                    thread::spawn(move || {
                        let mut window: Vec<u8> = Vec::new();
                        let mut buf = [0u8; 64 * 1024];
                        loop {
                            let n = match from.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => n,
                            };
                            if state.offline.load(Ordering::SeqCst) {
                                _ = from.shutdown(Shutdown::Both);
                                _ = to.shutdown(Shutdown::Both);
                                return;
                            }
                            window.extend_from_slice(&buf[..n]);
                            if !state.dropped.load(Ordering::SeqCst)
                                && window
                                    .windows(SNAPSHOT_POST.len())
                                    .any(|w| w == SNAPSHOT_POST)
                            {
                                armed.store(true, Ordering::SeqCst);
                            }
                            let keep = window.len().saturating_sub(SNAPSHOT_POST.len());
                            window.drain(..keep);
                            if to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        _ = to.shutdown(Shutdown::Write);
                    });
                }
                // server -> client, dropping the armed reply.
                {
                    let (mut from, mut to) = (server, client);
                    let state = Arc::clone(&shared);
                    thread::spawn(move || {
                        let mut buf = [0u8; 64 * 1024];
                        loop {
                            let mut n = match from.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => n,
                            };
                            // The answer to the snapshot POST: nothing of it is passed on
                            // before its status is known.
                            let answer = armed.swap(false, Ordering::SeqCst);
                            while answer && n < STORED.len() {
                                match from.read(&mut buf[n..]) {
                                    Ok(0) | Err(_) => return,
                                    Ok(more) => n += more,
                                }
                            }
                            if answer
                                && buf[..n].starts_with(STORED)
                                && !state.dropped.swap(true, Ordering::SeqCst)
                            {
                                // Before the client can see its connection end.
                                state.offline.store(then_offline, Ordering::SeqCst);
                                _ = to.shutdown(Shutdown::Both);
                                _ = from.shutdown(Shutdown::Both);
                                return;
                            }
                            if to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        _ = to.shutdown(Shutdown::Write);
                    });
                }
            }
        });
        (port, state)
    }

    const SNAPSHOT_POST: &[u8] = b"POST /repo/snapshots/";
    const STORED: &[u8] = b"HTTP/1.1 200 ";

    /// A repository behind a [`lossy_proxy`] and a config that backs up to it.
    struct LossySetup {
        dir: hodd_test_fixture::TestDir,
        _server: Server,
        /// The repository without the proxy.
        url: String,
        proxy: Arc<ProxyState>,
        config: std::path::PathBuf,
    }

    fn lossy_setup(then_offline: bool, options: &str) -> Result<LossySetup> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        fs::create_dir_all(d.join("server"))?;
        fs::create_dir_all(d.join("data"))?;
        fs::create_dir_all(d.join("state"))?;
        fs::write(d.join("data/a.txt"), b"alpha")?;
        fs::write(d.join("pw"), b"secret\n")?;
        let (server, url) = start_server(&d.join("server"))?;
        restic(&url, &d.join("pw"), &["init"]);
        let upstream: u16 = url
            .trim_start_matches("rest:http://127.0.0.1:")
            .split('/')
            .next()
            .context("no port in url")?
            .parse()?;
        let (port, proxy) = lossy_proxy(upstream, then_offline);
        let config = d.join("state/hodd.toml");
        fs::write(
            &config,
            format!(
                r#"
version = 1

[repository]
url = "rest:http://127.0.0.1:{port}/repo/"
password-file = "{pw}"
password-format = "plain"
host = "interop"

[repository.options]
{options}

[backup]
paths = ["{data}"]
vss = "off"
"#,
                pw = d.join("pw").display(),
                data = d.join("data").display()
            ),
        )?;
        Ok(LossySetup {
            dir,
            _server: server,
            url,
            proxy,
            config,
        })
    }

    /// The snapshot POST lands on the server but its reply is lost. The retry is refused,
    /// since the name is taken, and the bytes read back show that the upload succeeded.
    #[test]
    fn lost_snapshot_reply_is_recovered() -> Result<()> {
        let setup = lossy_setup(false, "")?;
        let d = setup.dir.path();
        back_up_with_hodd(&setup.config)?;
        assert!(
            setup.proxy.dropped.load(Ordering::SeqCst),
            "the proxy dropped a reply"
        );
        let status: Value = serde_json::from_slice(&fs::read(d.join("state/status.json"))?)?;
        let snaps = restic(&setup.url, &d.join("pw"), &["snapshots", "--json"]);
        let snaps: Value = serde_json::from_slice(&snaps.stdout)?;
        assert_eq!(snaps.as_array().context("snapshot list")?.len(), 1);
        assert!(status["snapshot_id"].is_string(), "{status}");
        assert_eq!(status["snapshot_id"], snaps[0]["id"], "{status}");
        restic(&setup.url, &d.join("pw"), &["check"]);
        Ok(())
    }

    /// The snapshot POST lands on the server, its reply is lost and the server stays out of
    /// reach, so nothing tells the run whether the snapshot is there: it fails with
    /// `commit = unknown` (exit 1). The next run finds the run tag and reconciles it as
    /// committed. It counts as partial, since the run could not find out either whether its
    /// repository lock was still there after the upload.
    #[test]
    fn lost_snapshot_reply_is_reconciled() -> Result<()> {
        let setup = lossy_setup(true, "retry = \"off\"")?;
        let (d, url, config) = (setup.dir.path(), &setup.url, &setup.config);
        let hodd = || {
            let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
                .env_clear()
                .args(["backup", "--config"])
                .arg(config)
                .output()
                .expect("run hodd");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let status = || -> Value {
            serde_json::from_str(
                &fs::read_to_string(d.join("state/status.json")).expect("read status.json"),
            )
            .expect("parse status.json")
        };

        let (code, err) = hodd();
        assert!(
            setup.proxy.dropped.load(Ordering::SeqCst),
            "the proxy dropped a reply"
        );
        assert_eq!(code, Some(1), "{err}");
        let s1 = status();
        assert_eq!(s1["commit"], "unknown", "{s1}");
        assert!(s1["snapshot_id"].is_null());
        let run1 = s1["run_id"].as_str().context("run_id")?.to_string();
        assert_eq!(
            s1["unresolved_runs"]
                .as_array()
                .context("unresolved_runs")?
                .len(),
            0
        );

        // The server has it anyway.
        let snaps = restic(url, &d.join("pw"), &["snapshots", "--json"]);
        let snaps: Value = serde_json::from_slice(&snaps.stdout)?;
        assert_eq!(snaps.as_array().context("snapshot list")?.len(), 1);
        let stored = snaps[0]["id"].as_str().context("snapshot id")?.to_string();

        setup.proxy.offline.store(false, Ordering::SeqCst);
        let (code, err) = hodd();
        assert_eq!(code, Some(0), "{err}");
        let s2 = status();
        let journal = fs::read_to_string(d.join("state/runs.jsonl"))?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let rec = journal
            .iter()
            .rev()
            .find(|j| j["run_id"] == run1.as_str())
            .context("run1 in journal")?;
        assert_eq!(rec["state"], "committed", "{rec}");
        assert_eq!(rec["reconciled"], true);
        assert_eq!(rec["snapshot_id"], stored.as_str());
        assert_eq!(rec["quality"], "partial", "{rec}");
        assert_eq!(s2["quality"], "complete", "{s2}");
        assert!(s2["parent_id"].is_null(), "{s2}");
        assert_eq!(
            s2["unresolved_runs"]
                .as_array()
                .context("unresolved_runs")?
                .len(),
            0
        );
        // The first run could not remove its lock. Its process is gone, so restic can.
        let password = d.join("pw");
        let err = Restic::new(url.as_str(), &password)?
            .run(&["check"])
            .expect_err("a check beside a lock");
        assert!(err.to_string().contains(&run1), "{err}");
        restic(url, &password, &["unlock"]);
        restic(url, &password, &["check"]);
        Ok(())
    }

    /// A repository on a rest-server, with a config whose before-snapshot hook runs `script`.
    /// In it, `restic` stands for the pinned binary with that repository.
    fn hooked_setup(d: &Path, script: &str) -> Result<(Server, Restic, PathBuf)> {
        fs::create_dir_all(d.join("server"))?;
        fs::create_dir_all(d.join("data"))?;
        fs::create_dir_all(d.join("state"))?;
        fs::write(d.join("data/a.txt"), b"alpha")?;
        let password = d.join("pw");
        fs::write(&password, b"secret\n")?;
        let (server, url) = start_server(&d.join("server"))?;
        init_pack_repository(&d.join("server/repo"), None)?;
        let hook = d.join("hook.sh");
        fs::write(
            &hook,
            format!(
                "cd '{}' || exit 1\nrestic() {{ '{}' --no-cache --password-file pw -r '{url}' \"$@\"; }}\n{script}\n",
                d.display(),
                interop::restic()?.display(),
            ),
        )?;
        let config = d.join("state/hodd.toml");
        fs::write(
            &config,
            format!(
                r#"
version = 1

[repository]
url = "{url}"
password-file = "{pw}"
password-format = "plain"
host = "interop"

[backup]
paths = ["{data}"]
vss = "off"

[[hook]]
name = "restic"
when = "before-snapshot"
command = ["/bin/sh", "{hook}"]
"#,
                pw = password.display(),
                data = d.join("data").display(),
                hook = hook.display(),
            ),
        )?;
        Ok((server, Restic::new(url.as_str(), &password)?, config))
    }

    fn status_in(d: &Path) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(
            d.join("state/status.json"),
        )?)?)
    }

    fn lock_files(d: &Path) -> Result<Vec<PathBuf>> {
        let dir = d.join("server/repo/locks");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        Ok(fs::read_dir(dir)?
            .map(|entry| Ok(entry?.path()))
            .collect::<io::Result<Vec<_>>>()?)
    }

    #[test]
    fn restic_reads_the_lock_of_a_backup_and_stays_out() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let (_server, restic, config) = hooked_setup(
            d,
            "restic check > check.txt 2>&1\necho $? > check.code\n\
             restic forget --keep-last 1 > forget.txt 2>&1\necho $? > forget.code\n\
             restic prune > prune.txt 2>&1\necho $? > prune.code\n\
             restic --no-lock list locks > ids\n\
             restic --no-lock cat lock \"$(cat ids)\" > lock.json",
        )?;
        back_up_with_hodd(&config)?;
        let status = status_in(d)?;
        assert_eq!(status["quality"], "complete", "{status}");
        assert_eq!(status["warnings"], serde_json::json!([]), "{status}");

        let run = status["run_id"].as_str().context("run_id")?;
        for command in ["check", "forget", "prune"] {
            let refusal = fs::read_to_string(d.join(format!("{command}.txt")))?;
            let code = fs::read_to_string(d.join(format!("{command}.code")))?;
            assert_eq!(code.trim(), "11", "{command}: {refusal}");
            assert!(
                refusal.contains("already locked") && refusal.contains(run),
                "{command}: {refusal}"
            );
        }
        let lock: Value = serde_json::from_slice(&fs::read(d.join("lock.json"))?)?;
        let holder = lock["username"].as_str().context("username")?;
        assert!(holder.ends_with(run), "{lock}");
        assert_eq!(lock["exclusive"], false, "{lock}");

        assert_eq!(lock_files(d)?, Vec::<PathBuf>::new());
        restic.run(&["check"])?;
        Ok(())
    }

    /// Whatever removed the lock, a prune may have run since.
    #[test]
    fn a_backup_whose_lock_was_removed_is_partial() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let (_server, restic, config) = hooked_setup(d, "restic unlock --remove-all")?;
        let out = backup_command(&config).output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{err}");
        let status = status_in(d)?;
        assert_eq!(status["commit"], "committed", "{status}");
        assert_eq!(status["quality"], "partial", "{status}");
        assert!(status["last_success"].is_null(), "{status}");
        assert!(
            status["errors"]
                .to_string()
                .contains("the lock was removed"),
            "{status}"
        );
        assert_eq!(lock_files(d)?, Vec::<PathBuf>::new());

        // The next one does not build on it.
        fs::write(d.join("hook.sh"), "exit 0\n")?;
        back_up_with_hodd(&config)?;
        let status = status_in(d)?;
        assert_eq!(status["quality"], "complete", "{status}");
        assert!(status["parent_id"].is_null(), "{status}");
        restic.run(&["check"])?;
        Ok(())
    }

    #[allow(unsafe_code)]
    #[test]
    fn a_backup_does_not_start_beside_an_exclusive_lock() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let (_server, restic, config) = hooked_setup(d, "touch hook-ran")?;
        let repo = d.join("server/repo");
        let mut check = Command::new(interop::restic()?)
            .env_clear()
            .args(["--no-cache", "check", "--password-file"])
            .arg(d.join("pw"))
            .arg("-r")
            .arg(&repo)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Restic waits 200 ms after it wrote its lock. Stopped then, it keeps the lock.
        let started = Instant::now();
        let is_lock = |path: &PathBuf| path.file_name().is_some_and(|name| name.len() == 64);
        while !lock_files(d)?.iter().any(is_lock) {
            assert!(check.try_wait()?.is_none(), "restic ended without a lock");
            assert!(started.elapsed() < Duration::from_secs(60));
            sleep(Duration::from_millis(1));
        }
        let pid = libc::pid_t::try_from(check.id())?;
        // SAFETY: the child has not been waited for, so its id is still its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let out = backup_command(&config).output();
        // SAFETY: as above.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        let checked = check.wait()?;
        let out = out?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(24), "{err}");
        assert!(err.contains("locked exclusively"), "{err}");
        assert!(checked.success(), "{checked}");
        let status = status_in(d)?;
        assert_eq!(status["exit_code"], 24, "{status}");
        assert_eq!(status["commit"], "not", "{status}");
        assert!(!d.join("hook-ran").exists());
        assert_eq!(lock_files(d)?, Vec::<PathBuf>::new());
        back_up_with_hodd(&config)?;
        restic.run(&["check"])?;
        Ok(())
    }

    #[test]
    fn restic_reads_what_hodd_wrote() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        fs::create_dir_all(d.join("server"))?;
        let data = d.join("data");
        make_restore_fixture(&data)?;
        fs::create_dir_all(d.join("state"))?;
        fs::write(d.join("pw"), b"secret\n")?;
        let (_server, url) = start_server(&d.join("server"))?;
        let password = d.join("pw");
        let restic = Restic::new(url.as_str(), &password)?;
        // The CLI uses the repository's pack targets. Set them when creating the fixture
        // repository on disk before the CLI publishes any backup objects over REST.
        init_pack_repository(&d.join("server/repo"), None)?;

        let config = d.join("state/hodd.toml");
        fs::write(
            &config,
            format!(
                r#"
version = 1

[repository]
url = "{url}"
password-file = "{pw}"
password-format = "plain"
host = "interop"

[backup]
paths = ["{data}", "{root_file}"]
vss = "off"

[exclude]
globs = ["**/excluded.txt"]
"#,
                pw = d.join("pw").display(),
                data = data.display(),
                root_file = d.join("file-root.txt").display()
            ),
        )?;
        fs::write(d.join("file-root.txt"), b"a file selected as a root")?;
        back_up_with_hodd(&config)?;
        let first: Value = serde_json::from_slice(&fs::read(d.join("state/status.json"))?)?;
        let first_id = first["snapshot_id"].as_str().context("first snapshot_id")?;
        fs::write(data.join("a.txt"), b"alpha2")?;
        File::open(data.join("a.txt"))?.set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789)),
        )?;
        back_up_with_hodd(&config)?;
        let status: Value =
            serde_json::from_str(&fs::read_to_string(d.join("state/status.json"))?)?;
        let id = status["snapshot_id"].as_str().context("snapshot_id")?;
        assert_eq!(status["parent_id"], first_id, "{status}");
        assert_eq!(status["summary"]["files_new"], 0, "{status}");
        assert_eq!(status["summary"]["files_changed"], 1, "{status}");
        let initial_files = first["summary"]["files_new"]
            .as_u64()
            .filter(|&count| count > 1)
            .context("expected multiple files in the first snapshot")?;
        assert_eq!(
            status["summary"]["files_unmodified"],
            initial_files - 1,
            "{status}"
        );

        restic.run(&["check", "--read-data"])?;

        // The raw snapshot file keeps the run tag. hodd-repo omits
        // summary.error_count when it is zero, so a clean run has no such field.
        let raw = restic.run(&["cat", "snapshot", id])?;
        let snap: Value = serde_json::from_slice(&raw.stdout)?;
        assert_eq!(
            snap["program_version"],
            concat!("hodd ", env!("CARGO_PKG_VERSION"))
        );
        assert!(snap["summary"].is_object(), "snapshot has a summary");
        assert!(snap["summary"].get("error_count").is_none());
        let tags: Vec<&str> = snap["tags"]
            .as_array()
            .context("tags")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            tags.len(),
            snap["tags"].as_array().context("tags")?.len(),
            "all tags are strings"
        );
        let run_id = status["run_id"].as_str().context("run_id")?;
        let run_tag = format!("hodd-run={run_id}");
        assert!(tags.contains(&run_tag.as_str()));

        let tree_ref = format!("{id}:{}", data.display());
        let tree = json_output(&restic, &["cat", "tree", &tree_ref])?;
        let nodes = tree["nodes"].as_array().context("nodes")?;
        assert!(nodes.iter().all(|n| n.get("generic_attributes").is_none()));
        let chunks = tree_node(&tree, "random.bin")?["content"]
            .as_array()
            .context("random.bin content IDs")?;
        assert!(chunks.len() > 1, "random.bin must span several chunks");
        assert_eq!(
            tree_node(&tree, "copy.bin")?["content"].as_array(),
            Some(chunks)
        );
        let sub_ref = format!("{tree_ref}/sub");
        let sub_tree = json_output(&restic, &["cat", "tree", &sub_ref])?;
        let sparse = tree_node(&sub_tree, "sparse.bin")?["content"]
            .as_array()
            .context("sparse.bin content IDs")?;
        assert!(
            sparse.windows(2).any(|pair| pair[0] == pair[1]),
            "the long hole must contain repeated zero chunks"
        );
        assert_index_layout(&restic, chunks)?;

        // An operator's full restore brings the directories above the roots too.
        let target = d.join("restore");
        restore_all(&restic, id, &data, &target)?;
        let restored_parent = target.join(d.strip_prefix("/")?);
        let restored_data = restored_parent.join("data");
        assert_restored_entry(&data, &restored_data)?;
        for above in directories_above(&data) {
            // Other tests change some of these meanwhile, so the snapshot is what to compare
            // with. That it holds what is on disk is tested beside stock restic's own backup.
            let node = directory_node(&restic, id, above)?;
            let found = fs::metadata(target.join(above.strip_prefix("/")?))?;
            let mode = node["mode"].as_u64().context("mode")?;
            assert_eq!(u64::from(found.mode() & 0o777), mode & 0o777, "{node}");
            let time: hodd_repo::jiff::Timestamp = serde_json::from_value(node["mtime"].clone())?;
            assert_eq!(
                (found.mtime(), found.mtime_nsec()),
                (time.as_second(), i64::from(time.subsec_nanosecond())),
                "{node}"
            );
            // Restic can give a directory away only as root.
            if unprivileged() {
                assert_eq!(found.uid(), fs::metadata(d)?.uid(), "{node}");
            } else {
                assert_eq!(node["uid"], found.uid(), "{node}");
            }
        }
        assert_restored_entry(
            &d.join("file-root.txt"),
            &restored_parent.join("file-root.txt"),
        )?;
        assert_eq!(
            fs::metadata(restored_data.join("sub/stable.txt"))?.ino(),
            fs::metadata(restored_data.join("hard-link"))?.ino(),
            "the restored names share an inode"
        );

        // An operator can take a file out of the snapshot afterwards.
        assert_nothing_to_repair(&restic, id)?;
        let removed = data.join("a.txt");
        restic.run(&["rewrite", "--exclude", utf8_path(&removed)?, id])?;
        let snapshots = json_output(&restic, &["snapshots", "--json"])?;
        let rewritten = snapshots
            .as_array()
            .context("snapshot list")?
            .iter()
            .find(|snapshot| snapshot["original"] == id)
            .and_then(|snapshot| snapshot["id"].as_str())
            .context("rewritten snapshot")?;
        let tree_ref = format!("{rewritten}:{}", data.display());
        let names = |tree: &Value| -> Result<Vec<Value>> {
            let nodes = tree["nodes"].as_array().context("nodes")?;
            Ok(nodes.iter().map(|node| node["name"].clone()).collect())
        };
        let mut expected = names(&tree)?;
        expected.retain(|name| name != "a.txt");
        let tree = json_output(&restic, &["cat", "tree", &tree_ref])?;
        assert_eq!(names(&tree)?, expected);
        Ok(())
    }

    /// Restores the whole snapshot `id`, sparsely, with the directories above `path`. In a user
    /// namespace, such as a sandbox makes, one of those can have an owner without an id there.
    /// Restic cannot give a directory away to that owner, reports it and restores the rest. So
    /// it must then complain of just those directories, and otherwise of nothing.
    fn restore_all(restic: &Restic, id: &str, path: &Path, target: &Path) -> Result<()> {
        let mut expected = std::collections::BTreeSet::new();
        for above in directories_above(path) {
            if owner_is_unmapped(above)? {
                let restored = target.join(above.strip_prefix("/")?);
                expected.insert(format!(
                    "{}: lchown {}: invalid argument",
                    above.display(),
                    restored.display()
                ));
            }
        }
        let args = ["restore", id, "--sparse", "--target", utf8_path(target)?];
        let failure = match restic.run(&args) {
            Ok(_) => String::new(),
            Err(e) if expected.is_empty() => return Err(e.into()),
            Err(e) => e.to_string(),
        };
        let found = failure
            .lines()
            .filter_map(|line| line.split_once("ignoring error for "))
            .map(|(_, error)| error.to_owned())
            .collect();
        assert_eq!(expected, found, "{failure}");
        Ok(())
    }

    /// Whether the owner or the group of `path` has no id in this process's user namespace. The
    /// kernel then shows the overflow id, which is an ordinary one where the namespace maps it.
    fn owner_is_unmapped(path: &Path) -> Result<bool> {
        let meta = fs::metadata(path)?;
        for (id, kind) in [(meta.uid(), "uid"), (meta.gid(), "gid")] {
            let overflow = fs::read_to_string(format!("/proc/sys/kernel/overflow{kind}"))?;
            if id != overflow.trim().parse::<u32>()? {
                continue;
            }
            let mut mapped = false;
            for line in fs::read_to_string(format!("/proc/self/{kind}_map"))?.lines() {
                let fields = line
                    .split_whitespace()
                    .map(str::parse)
                    .collect::<Result<Vec<u64>, _>>()?;
                let [first, _, count] = fields[..] else {
                    anyhow::bail!("{kind}_map: {line}");
                };
                mapped |= (first..first + count).contains(&u64::from(id));
            }
            if !mapped {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The directories above `path` that a snapshot has nodes for.
    fn directories_above(path: &Path) -> impl Iterator<Item = &Path> {
        path.ancestors().skip(1).filter(|p| p.parent().is_some())
    }

    /// The snapshot's node of the directory `path`.
    fn directory_node(restic: &Restic, id: &str, path: &Path) -> Result<Value> {
        let parent = path.parent().context("parent")?;
        let tree = json_output(
            restic,
            &["cat", "tree", &format!("{id}:{}", parent.display())],
        )?;
        let name = path.file_name().and_then(|n| n.to_str()).context("name")?;
        Ok(tree_node(&tree, name)?.clone())
    }

    /// Whether the tests run without root's rights to change owners.
    #[allow(unsafe_code)]
    fn unprivileged() -> bool {
        // SAFETY: the function has no arguments or preconditions.
        unsafe { libc::geteuid() != 0 }
    }

    /// Restic would encode every tree of the snapshot to the bytes hodd wrote, so `rewrite`
    /// accepts it and `repair snapshots` leaves it alone.
    fn assert_nothing_to_repair(restic: &Restic, id: &str) -> Result<()> {
        let out = restic.run(&["repair", "snapshots", "--dry-run", id])?;
        let report = String::from_utf8(out.stdout)?;
        assert!(
            report.contains("no snapshots would be modified"),
            "{report}"
        );
        Ok(())
    }

    /// Every node hodd records of a directory tree is the one stock restic records, key by key.
    /// Both back up into one repository, so equal content has equal ids.
    #[test]
    fn hodd_records_the_nodes_stock_restic_records() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let data = d.join("data");
        make_node_kinds(&data)?;
        fs::write(data.join("setuid"), b"setuid")?;
        fs::set_permissions(data.join("setuid"), Permissions::from_mode(0o4751))?;
        symlink(
            Path::new(std::ffi::OsStr::from_bytes(b"gone-\xff")),
            data.join("odd-link"),
        )?;
        fs::write(data.join("old"), b"before 1970")?;
        File::open(data.join("old"))?.set_times(
            FileTimes::new().set_modified(UNIX_EPOCH - Duration::new(1_000_000, 123_456_789)),
        )?;
        xattr::set(&data.join("a.txt"), b"user.note", b"kept")?;

        // Stock restic backs up no socket, so it gets a root of its own.
        let special = d.join("special");
        fs::create_dir(&special)?;
        fs::write(special.join("beside"), b"beside the socket")?;
        make_node(&special.join("socket"), libc::S_IFSOCK)?;
        let device = Path::new("/dev/null");

        let (id, _, restic) = local_backup(d, &[&data, &special, device])?;
        assert_nothing_to_repair(&restic, &id)?;
        restic.run(&["check", "--read-data"])?;
        let stock_id = stock_backup(&restic, &[&data, device])?;
        assert_ne!(stock_id, id);

        let nodes = |id: &str, dir: &Path| {
            json_output(
                &restic,
                &["cat", "tree", &format!("{id}:{}", dir.display())],
            )
        };
        let null = |id: &str| -> Result<Value> {
            Ok(tree_node(&nodes(id, Path::new("/dev"))?, "null")?.clone())
        };
        let ours = null(&id)?;
        assert_eq!(ours["type"], "chardev");
        assert_eq!(ours["device"], device.metadata()?.rdev());
        assert_eq!(ours, null(&stock_id)?);

        for above in directories_above(&data) {
            let found = fs::metadata(above)?;
            let mut ours = directory_node(&restic, &id, above)?;
            let mut stock = directory_node(&restic, &stock_id, above)?;
            assert_eq!(ours["inode"], found.ino(), "{ours}");
            assert_eq!(ours["uid"], found.uid(), "{ours}");
            for node in [&mut ours, &mut stock] {
                let node = node.as_object_mut().context("node")?;
                // Other tests create directories in some of these between the two backups.
                for changing in ["mtime", "atime", "ctime", "subtree"] {
                    _ = node.remove(changing);
                }
            }
            assert_eq!(ours, stock, "{}", above.display());
        }

        let mut kinds = std::collections::BTreeSet::new();
        let mut dirs = vec![data];
        while let Some(dir) = dirs.pop() {
            let (ours, stock) = (nodes(&id, &dir)?, nodes(&stock_id, &dir)?);
            let count = |tree: &Value| tree["nodes"].as_array().map(Vec::len);
            assert_eq!(count(&ours), Some(fs::read_dir(&dir)?.count()));
            assert_eq!(count(&ours), count(&stock));
            let ours = ours["nodes"].as_array().context("nodes")?;
            let stock = stock["nodes"].as_array().context("nodes")?;
            for (ours, stock) in ours.iter().zip(stock) {
                // A directory's node holds the id of its tree, so stock restic finds the trees
                // hodd stored and stores none of them again.
                assert_eq!(ours, stock, "{}", dir.display());
                let kind = ours["type"].as_str().context("type")?.to_owned();
                if kind == "dir" {
                    assert!(ours["subtree"].is_string(), "{ours}");
                    dirs.push(dir.join(ours["name"].as_str().context("name")?));
                }
                kinds.insert(kind);
            }
        }
        assert_eq!(
            kinds.into_iter().collect::<Vec<_>>(),
            ["dir", "fifo", "file", "symlink"]
        );

        let tree = nodes(&id, &special)?;
        let socket = tree_node(&tree, "socket")?;
        let meta = special.join("socket").symlink_metadata()?;
        assert_eq!(socket["type"], "socket");
        assert_eq!(socket["inode"], meta.ino());
        assert_eq!(socket["uid"], meta.uid());
        assert!(socket.get("links").is_none(), "{socket}");
        // Go's mode bit for a socket above the permissions.
        assert_eq!(socket["mode"], (1 << 24) | (meta.mode() & 0o777));
        // Restic passes over the socket and restores what is beside it.
        let target = d.join("restore");
        restic.run(&[
            "restore",
            &format!("{id}:{}", special.display()),
            "--target",
            utf8_path(&target)?,
        ])?;
        assert_eq!(fs::read(target.join("beside"))?, b"beside the socket");
        assert_eq!(fs::read_dir(&target)?.count(), 1);
        Ok(())
    }

    /// The same storage, served by a real rest-server and opened as a local repository, is
    /// missing over both or over neither, and every command exits alike.
    #[test]
    fn both_backends_agree_on_what_a_missing_repository_is() -> Result<()> {
        const MISSING: i32 = 10;
        const FATAL: i32 = 1;
        type Make = fn(&Path) -> Result<()>;

        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let served = d.join("server");
        fs::create_dir(&served)?;
        fs::write(d.join("pw"), b"secret\n")?;
        fs::write(d.join("a.txt"), b"alpha")?;
        let (_server, url) = start_server(&served)?;
        let cases: [(&str, i32, Make); 11] = [
            ("valid", 0, |repo| init_pack_repository(repo, None)),
            ("absent", MISSING, |_| Ok(())),
            ("empty", MISSING, |repo| Ok(fs::create_dir(repo)?)),
            ("no-config", MISSING, |repo| {
                init_pack_repository(repo, None)?;
                Ok(fs::remove_file(repo.join("config"))?)
            }),
            ("dangling-config", MISSING, |repo| {
                fs::create_dir(repo)?;
                Ok(symlink("gone", repo.join("config"))?)
            }),
            ("directory-config", FATAL, |repo| {
                Ok(fs::create_dir_all(repo.join("config"))?)
            }),
            ("empty-config", FATAL, |repo| {
                init_pack_repository(repo, None)?;
                fs::remove_file(repo.join("config"))?;
                Ok(fs::write(repo.join("config"), b"")?)
            }),
            ("garbage-config", FATAL, |repo| {
                init_pack_repository(repo, None)?;
                fs::remove_file(repo.join("config"))?;
                Ok(fs::write(repo.join("config"), [7; 200])?)
            }),
            ("unreadable-config", FATAL, |repo| {
                init_pack_repository(repo, None)?;
                let config = repo.join("config");
                fs::set_permissions(&config, Permissions::from_mode(0o000))?;
                refused(File::open(config).map(drop))
            }),
            ("file", FATAL, |repo| Ok(fs::write(repo, b"a file")?)),
            ("unsearchable", FATAL, |repo| {
                init_pack_repository(repo, None)?;
                fs::set_permissions(repo, Permissions::from_mode(0o600))?;
                refused(repo.join("config").metadata().map(drop))
            }),
        ];
        for (name, expected, make) in cases {
            let repo = served.join(name);
            make(&repo)?;
            let rest = url.replace("/repo/", &format!("/{name}/"));
            let local = format!("local:{}", repo.display());
            // Only REST takes options. A server error is not worth waiting for again.
            let retry = "[repository.options]\nretry = \"off\"";
            for (backend, url, options) in [("rest", rest, retry), ("local", local, "")] {
                let state = format!("{name}-{backend}");
                let config = d.join(format!("{state}.toml"));
                fs::write(
                    &config,
                    format!(
                        r#"
version = 1

[repository]
url = "{url}"
password-file = "{pw}"
password-format = "plain"
host = "interop"

{options}

[backup]
paths = ["{source}"]
state-dir = "{state}"
vss = "off"
"#,
                        pw = d.join("pw").display(),
                        source = d.join("a.txt").display(),
                    ),
                )?;
                for command in ["snapshots", "backup"] {
                    let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
                        .env_clear()
                        .args([command, "--config"])
                        .arg(&config)
                        .output()?;
                    assert_eq!(
                        out.status.code(),
                        Some(expected),
                        "{command}, {name} over {backend}: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            }
            if name == "absent" {
                assert!(!repo.exists(), "a failed run created the repository");
            }
            if name == "unsearchable" {
                fs::set_permissions(&repo, Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    /// Fails unless the permissions a case relies on really keep this user out.
    fn refused(access: io::Result<()>) -> Result<()> {
        match access {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
            Err(e) => Err(e.into()),
            Ok(()) => anyhow::bail!("permissions do not apply: running as root?"),
        }
    }

    #[test]
    fn restic_reads_uncompressed_hodd_packs() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let repo = d.join("repo");
        let password = d.join("pw");
        let source = d.join("data.bin");
        let config = d.join("hodd.toml");
        fs::write(&password, b"secret\n")?;
        let input = splitmix_bytes(2 << 20);
        fs::write(&source, &input)?;
        init_pack_repository(&repo, Some(0))?;
        fs::write(
            &config,
            format!(
                r#"
version = 1

[repository]
url = "local:{repo}"
password-file = "{password}"
password-format = "plain"
host = "interop"

[backup]
paths = ["{source}"]
vss = "off"
"#,
                repo = repo.display(),
                password = password.display(),
                source = source.display(),
            ),
        )?;
        back_up_with_hodd(&config)?;
        let status: Value = serde_json::from_slice(&fs::read(d.join("status.json"))?)?;
        let id = status["snapshot_id"].as_str().context("snapshot ID")?;
        let stock = Restic::new(repo.into_os_string(), &password)?;
        stock.run(&["check", "--read-data"])?;
        let mut data_blobs = 0;
        for index in stock_indexes(&stock)? {
            for pack in index["packs"].as_array().context("index packs")? {
                for blob in pack["blobs"].as_array().context("pack blobs")? {
                    if blob["type"] == "data" {
                        data_blobs += 1;
                        assert!(blob.get("uncompressed_length").is_none(), "{blob}");
                    }
                }
            }
        }
        assert!(data_blobs > 0, "expected uncompressed data blobs");
        let target = d.join("restore");
        // Only the fixture's directory: the owners of those above can be unmapped in a user
        // namespace, and restic then fails to reproduce them.
        let subtree = format!("{id}:{}", d.display());
        stock.run(&["restore", &subtree, "--target", utf8_path(&target)?])?;
        assert!(fs::read(target.join("data.bin"))? == input);
        Ok(())
    }

    /// Backs up `roots` with hodd into a new local repository and returns the snapshot id, the
    /// status and stock restic for that repository.
    fn local_backup(d: &Path, roots: &[&Path]) -> Result<(String, Value, Restic)> {
        let (config, restic) = local_setup(d, roots)?;
        back_up_with_hodd(&config)?;
        let (id, status) = last_backup(d)?;
        Ok((id, status, restic))
    }

    /// The snapshot id and the status of the last backup with a config from [`local_setup`].
    fn last_backup(d: &Path) -> Result<(String, Value)> {
        let status: Value = serde_json::from_slice(&fs::read(d.join("status.json"))?)?;
        let id = status["snapshot_id"].as_str().context("snapshot ID")?;
        Ok((id.to_owned(), status))
    }

    /// Creates a local repository and a config that backs up `roots` to it, and returns the
    /// config and stock restic for that repository.
    fn local_setup(d: &Path, roots: &[&Path]) -> Result<(PathBuf, Restic)> {
        let (repo, password, config) = (d.join("repo"), d.join("pw"), d.join("hodd.toml"));
        fs::write(&password, b"secret\n")?;
        let roots = roots
            .iter()
            .map(|root| utf8_path(root))
            .collect::<Result<Vec<_>>>()?;
        init_pack_repository(&repo, None)?;
        fs::write(
            &config,
            format!(
                r#"
version = 1

[repository]
url = "local:{repo}"
password-file = "{password}"
password-format = "plain"
host = "interop"

[backup]
paths = {roots:?}
vss = "off"
"#,
                repo = repo.display(),
                password = password.display(),
            ),
        )?;
        Ok((config, Restic::new(repo.into_os_string(), &password)?))
    }

    /// Backs up `roots` with stock restic, reading every file, and returns the snapshot id.
    fn stock_backup(restic: &Restic, roots: &[&Path]) -> Result<String> {
        let mut args = vec!["backup", "--force", "--json"];
        for root in roots {
            args.push(utf8_path(root)?);
        }
        String::from_utf8(restic.run(&args)?.stdout)?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .find_map(|line| line["snapshot_id"].as_str().map(str::to_owned))
            .context("stock snapshot ID")
    }

    fn only_snapshot(restic: &Restic) -> Result<String> {
        let snapshots = json_output(restic, &["snapshots", "--json"])?;
        assert_eq!(snapshots.as_array().context("snapshot list")?.len(), 1);
        Ok(snapshots[0]["id"]
            .as_str()
            .context("snapshot ID")?
            .to_owned())
    }

    /// The node's extended attributes as `(name, base64 value)`, in name order.
    fn node_xattrs(tree: &Value, name: &str) -> Result<Vec<(String, String)>> {
        let mut xattrs = tree_node(tree, name)?["extended_attributes"]
            .as_array()
            .with_context(|| format!("{name}: extended attributes"))?
            .iter()
            .map(|ea| {
                Ok((
                    ea["name"].as_str().context("name")?.to_owned(),
                    ea["value"].as_str().context("value")?.to_owned(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        xattrs.sort();
        Ok(xattrs)
    }

    /// ACLs and user attributes are recorded as stock restic records them,
    /// and it restores them. A name that is not UTF-8 is not restored, does not disturb an
    /// attribute whose real name looks like its replacement, and stays whole in the snapshot.
    #[test]
    fn restic_restores_extended_attributes_hodd_recorded() -> Result<()> {
        const GENUINE: &str = "user.\u{fffd}";
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let data = d.join("data");
        fs::create_dir_all(data.join("dir"))?;
        use std::os::unix::fs::MetadataExt as _;
        let acl = xattr::acl_for_user(data.metadata()?.uid());
        xattr::set(&data.join("dir"), b"system.posix_acl_default", &acl)?;
        for name in ["acl", "raw"] {
            fs::write(data.join(name), name)?;
        }
        xattr::set(&data.join("acl"), b"system.posix_acl_access", &acl)?;
        xattr::set(&data.join("acl"), b"user.note", b"kept \0 bytes")?;
        let raw = data.join("raw");
        xattr::set(&raw, b"user.\xfe", b"first")?;
        xattr::set(&raw, GENUINE.as_bytes(), b"genuine")?;
        xattr::set(&raw, b"user.\xff", b"second")?;

        let (id, status, restic) = local_backup(d, &[&data])?;
        let warnings = status["warnings"].to_string();
        assert!(
            warnings.contains("extended attributes stock restic cannot fully restore"),
            "{status}"
        );
        restic.run(&["check", "--read-data"])?;
        assert_nothing_to_repair(&restic, &id)?;
        let tree = json_output(
            &restic,
            &["cat", "tree", &format!("{id}:{}", data.display())],
        )?;
        for name in ["acl", "dir"] {
            assert!(tree_node(&tree, name)?.get("generic_attributes").is_none());
        }
        assert_eq!(
            tree_node(&tree, "raw")?["generic_attributes"][EXTENDED_ATTRIBUTES],
            serde_json::json!({"attributes": [
                {"name": "dXNlci7+", "value": "Zmlyc3Q="},
                {"name": "dXNlci7/", "value": "c2Vjb25k"},
            ]})
        );

        let stock = Restic::new(d.join("stock").into_os_string(), d.join("pw"))?;
        stock.run(&["init"])?;
        stock.run(&["backup", utf8_path(&data)?])?;
        let stock_tree = json_output(
            &stock,
            &[
                "cat",
                "tree",
                &format!("{}:{}", only_snapshot(&stock)?, data.display()),
            ],
        )?;
        for name in ["acl", "dir"] {
            assert_eq!(
                node_xattrs(&tree, name)?,
                node_xattrs(&stock_tree, name)?,
                "{name}"
            );
        }

        let target = d.join("restore");
        // Only the fixture's directory: the owners of those above can be unmapped in a user
        // namespace, and restic then fails to reproduce them.
        let restored = restic.run(&[
            "restore",
            &format!("{id}:{}", data.display()),
            "--exclude-xattr",
            "security.*",
            "--target",
            utf8_path(&target)?,
        ])?;
        let stderr = String::from_utf8_lossy(&restored.stderr).into_owned();
        assert_eq!(stderr.matches(EXTENDED_ATTRIBUTES).count(), 1, "{stderr}");
        for name in ["acl", "dir"] {
            assert_eq!(
                xattr::all(&target.join(name))?,
                xattr::all(&data.join(name))?,
                "{name}"
            );
        }
        assert_eq!(
            xattr::all(&target.join("raw"))?,
            [(GENUINE.as_bytes().to_vec(), b"genuine".to_vec())].into()
        );
        Ok(())
    }

    /// Setting a capability takes privileges an ordinary user lacks. Restic then says nothing,
    /// succeeds and skips the attributes the node lists after it, so hodd lists the others first.
    #[test]
    fn restic_restores_the_attributes_beside_a_file_capability() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let data = d.join("data");
        fs::create_dir(&data)?;
        let file = data.join("capable");
        fs::write(&file, b"capable")?;
        let acl = xattr::acl_for_user(file.metadata()?.uid());
        xattr::set(&file, b"system.posix_acl_access", &acl)?;
        xattr::set(&file, b"user.note", b"beside")?;
        if !xattr::file_capability(&file)? {
            return Ok(());
        }

        let (id, _, restic) = local_backup(d, &[&data])?;
        let stock_id = stock_backup(&restic, &[&data])?;
        let tree = |id: &str| {
            json_output(
                &restic,
                &["cat", "tree", &format!("{id}:{}", data.display())],
            )
        };
        let ours = tree(&id)?;
        assert_eq!(
            node_xattrs(&ours, "capable")?,
            node_xattrs(&tree(&stock_id)?, "capable")?
        );
        let listed = tree_node(&ours, "capable")?["extended_attributes"]
            .as_array()
            .context("extended attributes")?;
        let position = |name: &str| listed.iter().position(|ea| ea["name"] == name);
        let capability = position("security.capability").context("no capability recorded")?;
        for name in ["user.note", "system.posix_acl_access"] {
            assert!(position(name).context(name)? < capability, "{listed:?}");
        }

        let target = d.join("restore");
        // Restoring the file's attributes does not require reproducing the owners above data.
        let subtree = format!("{id}:{}", data.display());
        restic.run(&["restore", &subtree, "--target", utf8_path(&target)?])?;
        let restored = target.join("capable");
        assert!(xattr::get(&file, c"security.capability")?.is_some());
        assert!(
            xattr::get(&restored, c"security.capability")?.is_none(),
            "the restore could set a capability: running as root?"
        );
        assert_eq!(xattr::all(&restored)?, xattr::all(&file)?);
        assert_eq!(xattr::all(&restored)?.len(), 2);
        Ok(())
    }

    /// Root gets a file capability back, beside the other attributes. Restic also gives root's
    /// files their owner, and the kernel drops a capability when the owner is set, so the order
    /// of the two counts. An ordinary user's test runs both programs as root of a user
    /// namespace, where they read and write the capability as root of a host does. Only the
    /// kernel's stored form differs: it adds the namespace's owner.
    #[test]
    fn restic_restores_a_file_capability_as_root() -> Result<()> {
        // `xattr::NET_RAW` in base64.
        const NET_RAW: &str = "AQAAAgAgAAAAAAAAAAAAAAAAAAA=";
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let data = d.join("data");
        fs::create_dir(&data)?;
        let file = data.join("capable");
        fs::write(&file, b"capable")?;
        let acl = xattr::acl_for_user(file.metadata()?.uid());
        xattr::set(&file, b"system.posix_acl_access", &acl)?;
        xattr::set(&file, b"user.note", b"beside")?;
        if !xattr::file_capability(&file)? {
            return Ok(());
        }

        let (config, restic) = local_setup(d, &[&data])?;
        succeed(namespace::as_root(&mut backup_command(&config)))?;
        let (id, _) = last_backup(d)?;
        // The directories above belong to nobody in the namespace, so they are left out.
        let subtree = format!("{id}:{}", data.display());
        let tree = json_output(&restic, &["cat", "tree", &subtree])?;
        let node = tree_node(&tree, "capable")?;
        assert_eq!((&node["uid"], &node["gid"]), (&0.into(), &0.into()));
        let recorded = node_xattrs(&tree, "capable")?;
        let capability = recorded
            .iter()
            .find(|(name, _)| name == "security.capability");
        assert_eq!(
            capability.map(|(_, value)| value.as_str()),
            Some(NET_RAW),
            "{recorded:?}"
        );

        let target = d.join("restore");
        restic
            .as_root()
            .run(&["restore", &subtree, "--target", utf8_path(&target)?])?;
        let restored = target.join("capable");
        assert_eq!(fs::read(&restored)?, b"capable");
        let capability = xattr::get(&restored, c"security.capability")?;
        // The stored form starts with the revision, which differs in a namespace. The rest of
        // what root wrote follows, and the restored file must have all of the original's.
        assert_eq!(
            capability.as_deref().and_then(|value| value.get(4..20)),
            Some(&xattr::NET_RAW[4..]),
            "{capability:?}"
        );
        assert_eq!(capability, xattr::get(&file, c"security.capability")?);
        assert_eq!(xattr::all(&restored)?, xattr::all(&file)?);
        assert_eq!(xattr::all(&restored)?.len(), 2);
        Ok(())
    }

    /// Set to `1` where `/dev` has no block device, as in a container.
    const NO_BLOCK_DEVICE_VAR: &str = "HODD_TEST_NO_BLOCK_DEVICE";

    /// The first block device node directly in `/dev`. Creating one takes root of the whole
    /// system. `None` means that the environment declares there is none, and that this is so.
    /// Without the declaration it is an error, so the test does not lose its coverage unnoticed.
    fn block_device() -> Result<Option<PathBuf>> {
        let mut found = Vec::new();
        for entry in fs::read_dir("/dev")? {
            let entry = entry?;
            if entry.file_type()?.is_block_device() {
                found.push(entry.path());
            }
        }
        found.sort();
        let declared = std::env::var_os(NO_BLOCK_DEVICE_VAR);
        if let Some(value) = &declared {
            anyhow::ensure!(value == "1", "{NO_BLOCK_DEVICE_VAR} takes only the value 1");
        }
        match (found.into_iter().next(), declared) {
            (None, None) => anyhow::bail!(
                "/dev has no block device. Where that is so, set {NO_BLOCK_DEVICE_VAR}=1 to \
                 leave out what needs one"
            ),
            (Some(device), Some(_)) => {
                anyhow::bail!(
                    "{NO_BLOCK_DEVICE_VAR} is set, but {} exists",
                    device.display()
                )
            }
            (device, _) => Ok(device),
        }
    }

    /// Hodd records a real block device as stock restic does, as far as this user can read its
    /// metadata. Neither program opens it.
    #[test]
    fn a_block_device_is_recorded_as_stock_restic_records_it() -> Result<()> {
        let Some(device) = block_device()? else {
            return Ok(());
        };
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let before = device.symlink_metadata()?;
        let (id, _, restic) = local_backup(d, &[&device])?;
        restic.run(&["check", "--read-data"])?;
        assert_nothing_to_repair(&restic, &id)?;
        let stock_id = stock_backup(&restic, &[&device])?;
        assert_ne!(stock_id, id);
        let after = device.symlink_metadata()?;
        assert_eq!(
            (before.ino(), before.rdev()),
            (after.ino(), after.rdev()),
            "{} was replaced meanwhile",
            device.display()
        );

        let node = |id: &str| -> Result<Value> {
            let mut node = directory_node(&restic, id, &device)?;
            assert_eq!(node["type"], "dev", "{node}");
            assert_eq!(node["device"], before.rdev(), "{node}");
            assert_eq!(node["inode"], before.ino(), "{node}");
            // Go's mode bit for a device above the permissions.
            let mode = (1 << 26) | (before.mode() & 0o777);
            assert_eq!(node["mode"], mode, "{node}");
            // Whoever uses the device changes these between the two backups.
            for changing in ["mtime", "atime", "ctime"] {
                let removed = node.as_object_mut().context("node")?.remove(changing);
                assert!(removed.is_some(), "{changing}");
            }
            Ok(node)
        };
        assert_eq!(node(&id)?, node(&stock_id)?);
        Ok(())
    }

    /// A source with one directory: a file whose content was not captured, as the walk records
    /// a cloud placeholder (which Linux cannot create), beside an ordinary file.
    struct PlaceholderSource([PathBuf; 1]);

    impl ReadSource for PlaceholderSource {
        type Open = io::Cursor<&'static [u8]>;
        type Iter = std::vec::IntoIter<Result<ReadSourceEntry<Self::Open>, ReadSourceError>>;

        fn roots(&self) -> &[PathBuf] {
            &self.0
        }

        fn entries(&self) -> Self::Iter {
            use std::os::unix::fs::MetadataExt as _;
            let owner = fs::metadata(".").expect("working directory");
            let entry = |path: PathBuf, node_type, mode, content: Option<&'static [u8]>| {
                let time = Some(hodd_repo::jiff::Timestamp::UNIX_EPOCH);
                let meta = Metadata {
                    mode: Some(mode),
                    uid: Some(owner.uid()),
                    gid: Some(owner.gid()),
                    mtime: time,
                    atime: time,
                    ctime: time,
                    size: content.map_or(0, |bytes| bytes.len() as u64),
                    ..Metadata::default()
                };
                let name = path.file_name().unwrap_or_default();
                ReadSourceEntry {
                    node: Node::new_node(name, node_type, meta),
                    open: content.map(io::Cursor::new),
                    path,
                }
            };
            let root = &self.0[0];
            let mut placeholder = entry(root.join("placeholder"), NodeType::File, 0o640, Some(b""));
            _ = placeholder.node.generic_attributes.insert(
                CONTENT_NOT_CAPTURED.into(),
                serde_json::value::RawValue::from_string(
                    r#"{"reason":"cloud-placeholder"}"#.into(),
                )
                .expect("valid JSON"),
            );
            let above = root.parent().expect("the root is below another directory");
            let mut entries = ReadSourceEntry::synthesised_directories(above);
            entries.extend([
                entry(root.clone(), NodeType::Dir, 0x8000_01ed, None),
                entry(
                    root.join("ordinary"),
                    NodeType::File,
                    0o640,
                    Some(b"content"),
                ),
                placeholder,
            ]);
            entries.into_iter().map(Ok).collect::<Vec<_>>().into_iter()
        }
    }

    struct NoDiagnostics;

    impl BackupDiagnostics for NoDiagnostics {
        fn source_error(&self, path: &Path, _: SourceStage, message: &str) {
            panic!("{}: {message}", path.display());
        }

        fn file_size_changed(&self, path: &Path, _: u64, _: u64) {
            panic!("{}: size changed", path.display());
        }

        fn index_length_mismatch(&self, path: &Path, mismatch: &hodd_repo::IndexLengthMismatch) {
            panic!("{}: {mismatch}", path.display());
        }

        fn parent_tree_undecodable(&self, path: &Path, id: hodd_repo::TreeId, message: &str) {
            panic!("{}: parent tree {id}: {message}", path.display());
        }
    }

    /// Stock restic names the mark in one warning and restores everything else, including the
    /// rest of the marked entry's metadata. Without a marked entry it prints nothing.
    #[test]
    fn restic_restores_beside_an_entry_marked_not_captured() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let (repo, password) = (d.join("repo"), d.join("pw"));
        fs::write(&password, b"secret\n")?;
        let backend = Arc::new(LocalBackend::new(utf8_path(&repo)?));
        let opened = Repository::new(&RepositoryOptions::default(), backend).init(
            "secret",
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )?;
        fs::create_dir_all(repo.join("locks"))?;
        let _ = opened.to_indexed_ids()?.archive(
            &BackupOptions::default(),
            None,
            &PlaceholderSource([PathBuf::from("/data")]),
            SnapshotOptions::default()
                .host("interop".to_owned())
                .to_snapshot()?,
            &NoDiagnostics,
        )?;

        let restic = Restic::new(repo.into_os_string(), &password)?;
        restic.run(&["check", "--read-data"])?;
        let id = only_snapshot(&restic)?;
        let tree = json_output(&restic, &["cat", "tree", &format!("{id}:/data")])?;
        assert_eq!(
            tree_node(&tree, "placeholder")?["generic_attributes"],
            serde_json::json!({CONTENT_NOT_CAPTURED: {"reason": "cloud-placeholder"}})
        );
        for (exclude, warnings) in [("/none", 1), ("/data/placeholder", 0)] {
            let target = d.join(format!("restore-{warnings}"));
            let out = restic.run(&[
                "restore",
                "latest",
                "--exclude",
                exclude,
                "--target",
                utf8_path(&target)?,
            ])?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.matches(CONTENT_NOT_CAPTURED).count(),
                warnings,
                "{stderr}"
            );
            assert_eq!(fs::read(target.join("data/ordinary"))?, b"content");
            if warnings > 0 {
                let restored = fs::metadata(target.join("data/placeholder"))?;
                assert_eq!((restored.len(), restored.mode() & 0o777), (0, 0o640));
                assert_eq!(restored.mtime(), 0);
            }
        }
        Ok(())
    }

    fn back_up_with_hodd(config: &Path) -> Result<()> {
        succeed(&mut backup_command(config))
    }

    fn backup_command(config: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hodd"));
        command.env_clear().args(["backup", "--config"]).arg(config);
        command
    }

    fn succeed(command: &mut Command) -> Result<()> {
        let out = command.output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn init_pack_repository(path: &Path, compression: Option<i32>) -> Result<()> {
        let backend = Arc::new(LocalBackend::new(utf8_path(path)?));
        let mut options = ConfigOptions::default();
        options.set_datapack_size = Some(ByteSize::mib(1));
        options.set_datapack_size_limit = Some(ByteSize::mib(1));
        options.set_datapack_growfactor = Some(0);
        options.set_compression = compression;
        Repository::new(&RepositoryOptions::default(), backend).init(
            "secret",
            &KeyOptions::default(),
            &options,
        )?;
        Ok(())
    }

    fn utf8_path(path: &Path) -> Result<&str> {
        path.to_str().context("interop path must be UTF-8")
    }

    fn json_output(restic: &Restic, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_slice(&restic.run(args)?.stdout)?)
    }

    fn tree_node<'a>(tree: &'a Value, name: &str) -> Result<&'a Value> {
        tree["nodes"]
            .as_array()
            .context("tree nodes")?
            .iter()
            .find(|node| node["name"] == name)
            .with_context(|| format!("tree node {name}"))
    }

    fn stock_indexes(restic: &Restic) -> Result<Vec<Value>> {
        let ids = String::from_utf8(restic.run(&["list", "index"])?.stdout)?;
        ids.lines()
            .map(|id| json_output(restic, &["cat", "index", id]))
            .collect()
    }

    fn assert_index_layout(restic: &Restic, chunks: &[Value]) -> Result<()> {
        let indexes = stock_indexes(restic)?;
        assert!(indexes.len() > 1, "expected multiple index files");
        let mut data_packs = 0;
        let mut multi_blob_pack = false;
        let mut compressed = false;
        let mut copies = vec![0; chunks.len()];
        for index in indexes {
            for pack in index["packs"].as_array().context("index packs")? {
                let blobs = pack["blobs"].as_array().context("pack blobs")?;
                if blobs.iter().any(|blob| blob["type"] == "data") {
                    data_packs += 1;
                    multi_blob_pack |= blobs.len() > 1;
                }
                for blob in blobs.iter().filter(|blob| blob["type"] == "data") {
                    if blob["uncompressed_length"].as_u64().is_some_and(|n| n > 0) {
                        compressed = true;
                    }
                    for (chunk, count) in chunks.iter().zip(&mut copies) {
                        *count += usize::from(blob["id"] == *chunk);
                    }
                }
            }
        }
        assert!(data_packs > 1, "expected multiple data packs");
        assert!(
            multi_blob_pack,
            "expected a data pack containing several blobs"
        );
        assert!(compressed, "expected compressed data blobs");
        assert_eq!(
            copies,
            vec![1; chunks.len()],
            "duplicate files share stored blobs"
        );
        Ok(())
    }

    /// Creates a node of a type an ordinary user may create.
    fn make_node(path: &Path, kind: libc::mode_t) -> Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: path is NUL-terminated for the duration of the call.
        if unsafe { libc::mknod(path.as_ptr(), kind | 0o600, 0) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// Small entries of every kind stock restic backs up and an ordinary user can create.
    fn make_node_kinds(data: &Path) -> Result<()> {
        fs::create_dir_all(data.join("sub/deep/empty-dir"))?;
        fs::set_permissions(data.join("sub"), Permissions::from_mode(0o750))?;
        fs::write(data.join("a.txt"), b"alpha")?;
        fs::set_permissions(data.join("a.txt"), Permissions::from_mode(0o640))?;
        fs::write(data.join("sub/stable.txt"), b"linked data")?;
        fs::hard_link(data.join("sub/stable.txt"), data.join("hard-link"))?;
        symlink("sub/deep/empty-dir", data.join("symlink"))?;
        make_node(&data.join("fifo"), libc::S_IFIFO)?;
        fs::write(data.join("sub/deep/empty-file"), b"")?;
        let odd_name = OsString::from_vec(b"odd-\\\"-\xff".to_vec());
        fs::write(data.join(odd_name), b"odd name")?;
        Ok(())
    }

    fn make_restore_fixture(data: &Path) -> Result<()> {
        make_node_kinds(data)?;
        fs::write(data.join("excluded.txt"), b"must not be backed up")?;
        let random = splitmix_bytes(10 << 20);
        fs::write(data.join("random.bin"), &random)?;
        fs::write(data.join("copy.bin"), &random)?;
        let mut sparse = File::create(data.join("sub/sparse.bin"))?;
        sparse.write_all(b"before the hole")?;
        sparse.set_len(3 << 20)?;
        sparse.seek(SeekFrom::End(0))?;
        sparse.write_all(b"after the hole")?;
        // Vary the sizes of small, compressible blobs so they share a pack.
        for size in 1..=16 {
            fs::write(data.join(format!("sub/blob-{size}")), vec![7; size << 12])?;
        }
        Ok(())
    }

    fn splitmix_bytes(len: usize) -> Vec<u8> {
        let mut state = 0u64;
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len.div_ceil(8) {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut word = state;
            word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            bytes.extend_from_slice(&(word ^ (word >> 31)).to_le_bytes());
        }
        bytes.truncate(len);
        bytes
    }

    fn assert_restored_entry(source: &Path, restored: &Path) -> Result<()> {
        let src = fs::symlink_metadata(source)?;
        let dst = fs::symlink_metadata(restored)
            .with_context(|| format!("restored entry {}", restored.display()))?;
        assert_eq!(src.file_type(), dst.file_type(), "{}", source.display());
        assert_eq!(
            (src.mode(), src.uid(), src.gid(), src.modified()?),
            (dst.mode(), dst.uid(), dst.gid(), dst.modified()?),
            "{}",
            source.display()
        );
        if src.is_dir() {
            let names = |path: &Path| -> io::Result<_> {
                fs::read_dir(path)?
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<io::Result<std::collections::BTreeSet<_>>>()
            };
            let mut expected = names(source)?;
            let _ = expected.remove(std::ffi::OsStr::new("excluded.txt"));
            assert_eq!(names(restored)?, expected, "{}", source.display());
            for name in expected {
                assert_restored_entry(&source.join(&name), &restored.join(&name))?;
            }
        } else if src.is_file() {
            assert!(
                fs::read(source)? == fs::read(restored)?,
                "{}",
                source.display()
            );
        } else if src.is_symlink() {
            assert_eq!(fs::read_link(source)?, fs::read_link(restored)?);
        } else {
            assert!(src.file_type().is_fifo(), "{}", source.display());
        }
        Ok(())
    }

    /// A backup over TLS to a server whose CA the system trusts, checked by stock restic;
    /// without that trust nothing is sent.
    #[test]
    fn tls_backup_needs_a_trusted_server() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        for name in ["server", "data", "state"] {
            fs::create_dir_all(d.join(name))?;
        }
        fs::write(d.join("data/a.txt"), b"alpha")?;
        fs::write(d.join("pw"), b"secret\n")?;
        let (ca, cert, key) = (
            tls_fixture("ca.pem"),
            tls_fixture("server.pem"),
            tls_fixture("server-key.pem"),
        );
        let (_server, url) = start_server_with(
            "https",
            &d.join("server"),
            &["--no-auth", "--tls", "--tls-cert", &cert, "--tls-key", &key],
        )?;
        restic(&url, &d.join("pw"), &["--cacert", &ca, "init"]);
        let config = d.join("state/hodd.toml");
        fs::write(
            &config,
            format!(
                r#"
version = 1

[repository]
url = "{url}"
password-file = "{pw}"
password-format = "plain"
host = "interop"

[repository.options]
retry = "off"

[backup]
paths = ["{data}"]
vss = "off"
"#,
                pw = d.join("pw").display(),
                data = d.join("data").display()
            ),
        )?;
        let backup = |trusted: &str| {
            Command::new(env!("CARGO_BIN_EXE_hodd"))
                .env_clear()
                .env("SSL_CERT_FILE", trusted)
                .args(["backup", "--config"])
                .arg(&config)
                .output()
        };

        let out = backup(&tls_fixture("other-ca.pem"))?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains("the issuer is unknown"), "{err}");

        let out = backup(&ca)?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{err}");
        let snaps = restic(
            &url,
            &d.join("pw"),
            &["--cacert", &ca, "snapshots", "--json"],
        );
        let snaps: Value = serde_json::from_slice(&snaps.stdout)?;
        assert_eq!(snaps.as_array().context("snapshot list")?.len(), 1);
        let _ = restic(
            &url,
            &d.join("pw"),
            &["--cacert", &ca, "check", "--no-lock", "--read-data"],
        );
        Ok(())
    }

    /// The server's accounts: `alice` with [`ALICE`] and `bob` with `bob-pass`.
    const HTPASSWD: &str =
        "alice:{SHA}g3HdX6/UYiFmuRh+hjmoG4rVI2U=\nbob:{SHA}eeQU2GomNu5hx6odcdNLXz4ZPOg=\n";
    /// Every character that URL userinfo has to encode is one the login must decode.
    const ALICE: &str = "s3cr@t:/p%w";
    const ALICE_ENCODED: &str = "s3cr%40t%3A%2Fp%25w";

    /// Fails if a file below `dir` or `output` holds a secret in any form the login takes.
    /// The message does not repeat it.
    fn assert_no_login_in(dir: &Path, output: &Output) -> Result<()> {
        const FORMS: [&str; 8] = [
            ALICE,
            ALICE_ENCODED,
            "YWxpY2U6czNjckB0Oi9wJXc",
            "wrong-canary",
            "YWxpY2U6d3JvbmctY2FuYXJ5",
            "bob-pass",
            "Ym9iOmJvYi1wYXNz",
            "rest:http://alice:",
        ];
        fn check(what: &str, bytes: &[u8]) {
            for (i, form) in FORMS.iter().enumerate() {
                let found = bytes.windows(form.len()).any(|w| w == form.as_bytes());
                assert!(!found, "{what} holds secret form {i}");
            }
        }
        check("stdout", &output.stdout);
        check("stderr", &output.stderr);
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    check(&path.display().to_string(), &fs::read(&path)?);
                }
            }
        }
        Ok(())
    }

    /// Against a server that wants a login and keeps each user to their own prefix: hodd
    /// gets in with the right one from the config's URL or from `http-user` and a password
    /// file, is refused otherwise, and never shows it.
    #[test]
    fn a_server_with_logins_serves_only_the_right_one() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        for name in ["server", "data"] {
            fs::create_dir_all(d.join(name))?;
        }
        fs::write(d.join("data/a.txt"), b"alpha")?;
        fs::write(d.join("pw"), b"secret\n")?;
        fs::write(d.join("htpasswd"), HTPASSWD)?;
        let (_server, url) = start_server_with(
            "http",
            &d.join("server"),
            &[
                "--private-repos",
                "--htpasswd-file",
                utf8_path(&d.join("htpasswd"))?,
            ],
        )?;
        let url = |login: &str, user: &str| {
            url.replace("http://", &format!("http://{login}"))
                .replace("/repo/", &format!("/{user}/repo/"))
        };
        // Bob's login is good, so only the prefix can keep him out of alice's.
        let _ = Restic::new(url("", "bob"), d.join("pw"))?
            .login("bob", "bob-pass")
            .run(&["init"])?;
        let alice = Restic::new(url("", "alice"), d.join("pw"))?.login("alice", ALICE);
        let _ = alice.run(&["init"])?;

        let run = |name: &str, login: &str, keys: &str| -> Result<Output> {
            let config = d.join(format!("{name}.toml"));
            fs::write(
                &config,
                format!(
                    r#"
version = 1

[repository]
url = "{url}"
password-file = "{pw}"
password-format = "plain"
host = "interop"
{keys}

[repository.options]
retry = "off"

[backup]
paths = ["{data}"]
state-dir = "{name}"
vss = "off"
"#,
                    url = url(login, "alice"),
                    pw = d.join("pw").display(),
                    data = d.join("data").display()
                ),
            )?;
            if !keys.is_empty() {
                let mut set = Command::new(env!("CARGO_BIN_EXE_hodd"))
                    .env_clear()
                    .args(["password", "set", "--http", "--config"])
                    .arg(&config)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                writeln!(set.stdin.take().context("stdin")?, "{ALICE}")?;
                let set = set.wait_with_output()?;
                assert_no_login_in(&d.join("data"), &set)?;
                assert!(set.status.success());
            }
            let output = Command::new(env!("CARGO_BIN_EXE_hodd"))
                .env_clear()
                .args(["backup", "-v", "--config"])
                .arg(&config)
                .output()?;
            assert_no_login_in(&d.join(name), &output)?;
            Ok(output)
        };

        for (name, login) in [
            ("none", ""),
            ("wrong", "alice:wrong-canary@"),
            ("other", "bob:bob-pass@"),
        ] {
            let output = run(name, login, "")?;
            let err = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{name}: {err}");
            assert!(err.contains("access denied (HTTP 401)"), "{name}: {err}");
        }
        let encoded = format!("alice:{ALICE_ENCODED}@");
        for (count, name, login, keys) in [
            (1, "url", encoded.as_str(), ""),
            (
                2,
                "file",
                "",
                "http-user = 'alice'\nhttp-password-file = 'http-password'",
            ),
        ] {
            let output = run(name, login, keys)?;
            let err = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{name}: {err}");
            let snapshots = json_output(&alice, &["snapshots", "--json"])?;
            let snapshots = snapshots.as_array().context("snapshot list")?;
            assert_eq!(snapshots.len(), count, "{name}");
            let status: Value =
                serde_json::from_slice(&fs::read(d.join(name).join("status.json"))?)?;
            assert!(snapshots.iter().any(|s| s["id"] == status["snapshot_id"]));
        }
        let _ = alice.run(&["check", "--read-data"])?;
        Ok(())
    }

    /// An open run whose snapshot carries the unrepaired-trees tag reconciles as partial
    /// for that tag alone.
    #[test]
    fn an_open_run_with_the_unrepaired_tag_reconciles_as_partial() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let d = dir.path();
        let data = d.join("data");
        fs::create_dir_all(&data)?;
        fs::write(data.join("a.txt"), b"alpha")?;
        // This run also binds the journal to the repository.
        let (_, _, restic) = local_backup(d, &[&data])?;
        for (run_id, extra) in [
            ("clean", "other"),
            ("tagged", hodd_repo::UNREPAIRED_TREES_TAG),
        ] {
            let run_tag = format!("hodd-run={run_id}");
            restic.run(&[
                "backup",
                "--host",
                "interop",
                "--tag",
                &run_tag,
                "--tag",
                extra,
                utf8_path(&data)?,
            ])?;
            let entry = serde_json::json!({
                "run_id": run_id,
                "state": "started",
                "time": "2026-01-01T00:00:00Z",
            });
            let mut journal = File::options().append(true).open(d.join("runs.jsonl"))?;
            writeln!(journal, "{entry}")?;
        }
        let snapshots = json_output(&restic, &["snapshots", "--json"])?;
        let snapshot = |run_id: &str| -> Result<Value> {
            let run_tag = format!("hodd-run={run_id}");
            let mut found = snapshots
                .as_array()
                .context("snapshot list")?
                .iter()
                .filter(|s| {
                    s["tags"]
                        .as_array()
                        .is_some_and(|tags| tags.iter().any(|t| *t == run_tag.as_str()))
                });
            let snapshot = found.next().context("no snapshot of the run")?;
            assert!(found.next().is_none());
            // Nothing but the tag may tell the two apart.
            assert!(snapshot["summary"].is_object(), "{snapshot}");
            for (of, key) in [
                (snapshot, "original"),
                (&snapshot["summary"], "error_count"),
                (&snapshot["summary"], "unrepaired_trees"),
            ] {
                assert!(of.get(key).is_none(), "{key}: {snapshot}");
            }
            Ok(snapshot["id"].clone())
        };

        let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .env_clear()
            .args(["backup", "--dry-run", "--config"])
            .arg(d.join("hodd.toml"))
            .output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        let journal = fs::read_to_string(d.join("runs.jsonl"))?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        for (run, quality) in [("clean", "complete"), ("tagged", "partial")] {
            let entry = journal
                .iter()
                .rfind(|e| e["run_id"] == run)
                .context("run in journal")?;
            assert_eq!(entry["state"], "committed", "{entry}");
            assert_eq!(entry["reconciled"], true, "{entry}");
            assert_eq!(entry["snapshot_id"], snapshot(run)?, "{entry}");
            assert_eq!(entry["quality"], quality, "{entry}");
        }
        Ok(())
    }

    #[test]
    fn append_only_index_reupload_preserves_original_bytes() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (_server, url) = start_server(dir.path())?;
        fs::create_dir_all(dir.path().join("repo/index"))?;
        let object = index_upload_url(&url)?;
        let client = upload_client();
        let response = client.post(&object).send(INDEX_UPLOAD)?;
        assert_eq!(response.status(), StatusCode::OK);
        for payload in [INDEX_UPLOAD, "attempted replacement"] {
            let response = client.post(&object).send(payload)?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(download(&client, &object)?, INDEX_UPLOAD.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn index_is_readable_after_directory_sync_failure() -> Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let indexes = dir.path().join("repo/index");
        fs::create_dir_all(&indexes)?;
        let (_server, url) = start_server(dir.path())?;
        let object = index_upload_url(&url)?;
        let client = upload_client();

        // Write and search permissions allow the temporary file and rename. The server's
        // subsequent open of the directory for syncing requires read permission.
        let permissions = fs::metadata(&indexes)?.permissions();
        fs::set_permissions(&indexes, Permissions::from_mode(0o300))?;
        let result = (|| -> Result<_> {
            match File::open(&indexes) {
                Ok(_) => anyhow::bail!("a mode 0300 directory is readable: running as root?"),
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    let status = client.post(&object).send(INDEX_UPLOAD)?.status();
                    Ok((status, download(&client, &object)?))
                }
                Err(err) => Err(err.into()),
            }
        })();
        fs::set_permissions(&indexes, permissions)?;
        let (status, stored) = result?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(stored, INDEX_UPLOAD.as_bytes());
        assert_eq!(
            client.post(&object).send(INDEX_UPLOAD)?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(download(&client, &object)?, INDEX_UPLOAD.as_bytes());
        Ok(())
    }

    const INDEX_UPLOAD: &str = "index upload fixture";

    fn index_upload_url(url: &str) -> Result<String> {
        // SHA-256 of INDEX_UPLOAD. The server checks the upload against its name.
        const ID: &str = "e8521622be9f401d46e05a8bf88efc6ee2f53880e88c5958d22d878a8dca7052";
        let url = url.strip_prefix("rest:").context("REST URL prefix")?;
        Ok(format!("{url}index/{ID}"))
    }

    fn upload_client() -> Agent {
        Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .new_agent()
    }

    fn download(client: &Agent, url: &str) -> Result<Vec<u8>> {
        let mut response = client.get(url).call()?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(response.body_mut().read_to_vec()?)
    }
}
