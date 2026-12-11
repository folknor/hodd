//! Interop against a real `rest-server --append-only` with stock `restic` (docs/design.md
//! §12). Ignored: needs `rest-server` and `restic` on PATH (or `HODD_REST_SERVER` /
//! `HODD_RESTIC` pointing at them). Run with
//!
//! ```text
//! brokkr check -- --test rest_server -- --ignored
//! ```
#![cfg(unix)]

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;

fn tool(env: &str, name: &str) -> PathBuf {
    std::env::var_os(env).map_or_else(|| PathBuf::from(name), PathBuf::from)
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        _ = self.0.kill();
        _ = self.0.wait();
    }
}

fn start_server(data: &Path) -> (Server, String) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(tool("HODD_REST_SERVER", "rest-server"))
        .args(["--append-only", "--no-auth", "--listen"])
        .arg(format!("127.0.0.1:{port}"))
        .arg("--path")
        .arg(data)
        .spawn()
        .expect("rest-server not found (set HODD_REST_SERVER)");
    let server = Server(child);
    let t = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "rest-server did not start"
        );
        sleep(Duration::from_millis(50));
    }
    (server, format!("rest:http://127.0.0.1:{port}/repo/"))
}

fn restic(repo: &str, pw: &Path, args: &[&str]) -> Output {
    let out = Command::new(tool("HODD_RESTIC", "restic"))
        .arg("-r")
        .arg(repo)
        .arg("--password-file")
        .arg(pw)
        .args(args)
        .output()
        .expect("restic not found (set HODD_RESTIC)");
    assert!(
        out.status.success(),
        "restic {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
#[ignore = "needs rest-server and restic"]
fn restic_reads_what_hodd_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::create_dir_all(d.join("server")).unwrap();
    fs::create_dir_all(d.join("data/sub")).unwrap();
    fs::create_dir_all(d.join("state")).unwrap();
    fs::write(d.join("data/a.txt"), b"alpha").unwrap();
    fs::write(d.join("data/sub/b.bin"), vec![7u8; 3 << 20]).unwrap();
    fs::write(d.join("pw"), b"secret\n").unwrap();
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
    )
    .unwrap();
    let hodd = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_hodd"))
            .args(args)
            .arg("--config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "hodd {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    hodd(&["backup"]);
    fs::write(d.join("data/a.txt"), b"alpha2").unwrap();
    hodd(&["backup"]);
    let status: Value =
        serde_json::from_str(&fs::read_to_string(d.join("state/status.json")).unwrap()).unwrap();
    let id = status["snapshot_id"].as_str().unwrap();
    assert!(status["parent_id"].is_string(), "second run is incremental");

    restic(&restic_url, &d.join("pw"), &["check", "--read-data"]);

    // The raw snapshot file keeps the run tag. rustic_core omits
    // summary.error_count when it is zero, so a clean run has no such field.
    let raw = restic(&restic_url, &d.join("pw"), &["cat", "snapshot", id]);
    let snap: Value = serde_json::from_slice(&raw.stdout).unwrap();
    assert!(snap["summary"].is_object(), "snapshot has a summary");
    assert!(snap["summary"].get("error_count").is_none());
    let tags: Vec<&str> = snap["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    assert!(tags.contains(&format!("hodd-run={}", status["run_id"].as_str().unwrap()).as_str()));

    let target = d.join("restore");
    restic(
        &restic_url,
        &d.join("pw"),
        &["restore", id, "--target", target.to_str().unwrap()],
    );
    let restored = target.join(d.join("data").strip_prefix("/").unwrap());
    assert_eq!(fs::read(restored.join("a.txt")).unwrap(), b"alpha2");
    assert_eq!(
        fs::read(restored.join("sub/b.bin")).unwrap(),
        vec![7u8; 3 << 20]
    );
}
