//! Interop against a real `rest-server --append-only` with stock `restic` (docs/design.md
//! §12). On Linux x86_64, runs against release binaries in `interop-bin/`; a missing binary
//! fails the test. Fetch them with `scripts/fetch-interop-bins.sh`.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;

/// Release versions shared with `scripts/fetch-interop-bins.sh`.
const INTEROP_VERSIONS: &str = include_str!("../../../scripts/interop-versions.env");

fn release_version(key: &str) -> &str {
    INTEROP_VERSIONS
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, version)| (name == key).then_some(version))
        .expect("interop release version is defined")
}

fn restic_binary() -> String {
    format!("restic_{}_linux_amd64", release_version("RESTIC_VERSION"))
}

fn rest_server_binary() -> String {
    format!(
        "rest-server_{}_linux_amd64/rest-server",
        release_version("REST_SERVER_VERSION")
    )
}

fn tool(rel: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../interop-bin")
        .join(rel);
    assert!(
        path.is_file(),
        "{} missing: run scripts/fetch-interop-bins.sh",
        path.display()
    );
    path
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        _ = self.0.kill();
        _ = self.0.wait();
    }
}

fn start_server(data: &Path) -> (Server, String) {
    let log = tempfile::NamedTempFile::new().expect("create rest-server log");
    let child = Command::new(tool(&rest_server_binary()))
        .env_clear()
        .args(["--append-only", "--no-auth", "--listen", "127.0.0.1:0"])
        .arg("--path")
        .arg(data)
        .stderr(Stdio::from(log.reopen().expect("reopen rest-server log")))
        .spawn()
        .expect("spawn rest-server");
    let mut server = Server(child);
    let t = Instant::now();
    loop {
        let output = fs::read_to_string(log.path()).expect("read rest-server log");
        if let Some(status) = server.0.try_wait().expect("poll rest-server") {
            panic!("rest-server exited with {status}: {output}");
        }
        // The pinned release logs the bound address after creating the listener.
        if let Some(addr) = output
            .lines()
            .find_map(|line| line.strip_prefix("start server on "))
            .and_then(|addr| addr.parse::<SocketAddrV4>().ok())
        {
            return (server, format!("rest:http://{addr}/repo/"));
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "rest-server did not report its listener: {output}"
        );
        sleep(Duration::from_millis(50));
    }
}

fn restic(repo: &str, pw: &Path, args: &[&str]) -> Output {
    let out = Command::new(tool(&restic_binary()))
        .arg("-r")
        .arg(repo)
        .arg("--password-file")
        .arg(pw)
        .args(args)
        .output()
        .expect("spawn restic");
    assert!(
        out.status.success(),
        "restic {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A TCP proxy in front of `upstream` that forwards everything, except that the reply to
/// the first `POST /repo/snapshots/...` is swallowed and that connection closed: the server
/// has stored the snapshot, the client never hears so (design §7, "lost reply").
/// Returns the proxy port and a flag that is set once a reply was dropped.
fn lossy_proxy(upstream: u16) -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let port = listener.local_addr().expect("proxy address").port();
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { break };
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
                let (armed, flag) = (Arc::clone(&armed), Arc::clone(&flag));
                thread::spawn(move || {
                    let mut window: Vec<u8> = Vec::new();
                    let mut buf = [0u8; 64 * 1024];
                    loop {
                        let n = match from.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        window.extend_from_slice(&buf[..n]);
                        if !flag.load(Ordering::SeqCst)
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
                let flag = Arc::clone(&flag);
                thread::spawn(move || {
                    let mut buf = [0u8; 64 * 1024];
                    loop {
                        let n = match from.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        if armed.load(Ordering::SeqCst) && !flag.swap(true, Ordering::SeqCst) {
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
    (port, dropped)
}

const SNAPSHOT_POST: &[u8] = b"POST /repo/snapshots/";

/// The snapshot POST lands on the server but its reply is lost: the retry gets 403 from the
/// append-only server (snapshots go through `write_bytes`, which has no readback, unlike
/// `write_new`), the run fails with `commit = unknown` (exit 1), and the next run
/// finds the run tag and reconciles it as committed (design §7, §12).
#[test]
fn lost_snapshot_reply_is_reconciled() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path();
    fs::create_dir_all(d.join("server"))?;
    fs::create_dir_all(d.join("data"))?;
    fs::create_dir_all(d.join("state"))?;
    fs::write(d.join("data/a.txt"), b"alpha")?;
    fs::write(d.join("pw"), b"secret\n")?;
    let (_server, url) = start_server(&d.join("server"));
    restic(&url, &d.join("pw"), &["init"]);
    let upstream: u16 = url
        .trim_start_matches("rest:http://127.0.0.1:")
        .split('/')
        .next()
        .context("no port in url")?
        .parse()?;
    let (proxy, dropped) = lossy_proxy(upstream);

    let config = d.join("state/hodd.toml");
    fs::write(
        &config,
        format!(
            r#"
[repository]
url = "rest:http://127.0.0.1:{proxy}/repo/"
password-file = "{pw}"
password-format = "plain"
host = "interop"

[backup]
paths = ["{data}"]
vss = "off"
"#,
            pw = d.join("pw").display(),
            data = d.join("data").display()
        ),
    )?;
    let hodd = || {
        let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .env_clear()
            .args(["backup", "--config"])
            .arg(&config)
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
    assert!(dropped.load(Ordering::SeqCst), "the proxy dropped a reply");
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
    let snaps = restic(&url, &d.join("pw"), &["snapshots", "--json"]);
    let snaps: Value = serde_json::from_slice(&snaps.stdout)?;
    assert_eq!(snaps.as_array().context("snapshot list")?.len(), 1);
    let stored = snaps[0]["id"].as_str().context("snapshot id")?.to_string();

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
    assert_eq!(
        s2["parent_id"],
        stored.as_str(),
        "the reconciled run is the parent"
    );
    assert_eq!(
        s2["unresolved_runs"]
            .as_array()
            .context("unresolved_runs")?
            .len(),
        0
    );
    restic(&url, &d.join("pw"), &["check"]);
    Ok(())
}

#[test]
fn restic_reads_what_hodd_wrote() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path();
    fs::create_dir_all(d.join("server"))?;
    fs::create_dir_all(d.join("data/sub"))?;
    fs::create_dir_all(d.join("state"))?;
    fs::write(d.join("data/a.txt"), b"alpha")?;
    fs::write(d.join("data/sub/b.bin"), vec![7u8; 3 << 20])?;
    fs::write(d.join("pw"), b"secret\n")?;
    let (_server, url) = start_server(&d.join("server"));
    let restic_url = url.clone();
    restic(&restic_url, &d.join("pw"), &["init"]);

    let config = d.join("state/hodd.toml");
    fs::write(
        &config,
        format!(
            r#"
[repository]
url = "{url}"
password-file = "{pw}"
password-format = "plain"
host = "interop"

[backup]
paths = ["{data}"]
vss = "off"
"#,
            pw = d.join("pw").display(),
            data = d.join("data").display()
        ),
    )?;
    let hodd = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .env_clear()
            .args(args)
            .arg("--config")
            .arg(&config)
            .output()
            .expect("run hodd");
        assert!(
            out.status.success(),
            "hodd {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    hodd(&["backup"]);
    fs::write(d.join("data/a.txt"), b"alpha2")?;
    hodd(&["backup"]);
    let status: Value = serde_json::from_str(&fs::read_to_string(d.join("state/status.json"))?)?;
    let id = status["snapshot_id"].as_str().context("snapshot_id")?;
    assert!(status["parent_id"].is_string(), "second run is incremental");

    restic(&restic_url, &d.join("pw"), &["check", "--read-data"]);

    // The raw snapshot file keeps the run tag. hodd-repo omits
    // summary.error_count when it is zero, so a clean run has no such field.
    let raw = restic(&restic_url, &d.join("pw"), &["cat", "snapshot", id]);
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

    // restic parses every tree hodd wrote (hodd-repo's Node carries generic_attributes);
    // on Linux nodes carry no generic attributes.
    let ls = restic(&restic_url, &d.join("pw"), &["ls", "--json", id]);
    let lines = String::from_utf8(ls.stdout)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        lines
            .iter()
            .any(|n| n["name"] == "b.bin" && n["type"] == "file"),
        "{lines:?}"
    );
    let tree_ref = format!("{id}:{}", d.join("data").display());
    let tree = restic(&restic_url, &d.join("pw"), &["cat", "tree", &tree_ref]);
    let tree: Value = serde_json::from_slice(&tree.stdout)?;
    let nodes = tree["nodes"].as_array().context("nodes")?;
    assert_eq!(nodes.len(), 2, "{tree}");
    assert!(nodes.iter().all(|n| n.get("generic_attributes").is_none()));

    // Restore the backed-up root directly. Synthetic path ancestors have no
    // ownership metadata, and restic's lchown can fail in a user namespace.
    let target = d.join("restore");
    restic(
        &restic_url,
        &d.join("pw"),
        &[
            "restore",
            &tree_ref,
            "--target",
            target.to_str().context("target path is utf-8")?,
        ],
    );
    assert_eq!(fs::read(target.join("a.txt"))?, b"alpha2");
    assert_eq!(fs::read(target.join("sub/b.bin"))?, vec![7u8; 3 << 20]);
    Ok(())
}
