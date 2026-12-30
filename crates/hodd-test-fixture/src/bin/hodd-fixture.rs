//! `hodd-fixture`, what the Windows test scripts need done through the Windows API. It is a
//! program of its own so that no test command is in `hodd`. Never distributed.

#![deny(unsafe_code)]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::io::Write;
    use std::os::windows::io::AsHandle;

    // The console commands leave the console, after which the standard handles may change.
    let stderr = std::io::stderr().as_handle().try_clone_to_owned();
    match windows::run() {
        Ok(code) => code,
        Err(error) => {
            if let Ok(stderr) = stderr {
                _ = writeln!(std::fs::File::from(stderr), "hodd-fixture: {error}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("hodd-fixture: only for Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod windows {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::path::Path;
    use std::process::{Command, ExitCode};

    use hodd_test_fixture::{acl, console, ea};

    const USAGE: &str = "usage: hodd-fixture unmarked-acl FOLDER | ea-set PATH | ea-check PATH | \
                         console-interrupt PID [OTHER-PID...] | console-close PID | \
                         run-with-ctrl-c PROGRAM [ARGUMENT...]";
    const PROBE_NAME: &str = "HODD.PROBE";
    const PROBE_VALUE: &[u8] = b"extended attribute bytes";

    pub fn run() -> io::Result<ExitCode> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the program's own arguments, which it does not record"
        )]
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        let [command, target, rest @ ..] = args.as_slice() else {
            return Err(io::Error::other(USAGE));
        };
        let path = Path::new(target);
        match (command.to_str(), rest) {
            (Some("unmarked-acl"), []) => acl::unmarked(path)?,
            (Some("ea-set"), []) => {
                ea::set(path, &[(PROBE_NAME, PROBE_VALUE)])?;
                check_probe(path)?;
            }
            (Some("ea-check"), []) => check_probe(path)?,
            (Some("console-interrupt"), others) => {
                let others = others
                    .iter()
                    .map(|other| pid(other))
                    .collect::<io::Result<Vec<_>>>()?;
                console::interrupt(pid(target)?, &others)?;
            }
            (Some("console-close"), []) => console::close(pid(target)?)?,
            (Some("run-with-ctrl-c"), arguments) => return with_ctrl_c(target, arguments),
            _ => return Err(io::Error::other(USAGE)),
        }
        Ok(ExitCode::SUCCESS)
    }

    fn pid(text: &OsStr) -> io::Result<u32> {
        text.to_str()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| io::Error::other(format!("not a process id: {}", text.display())))
    }

    fn check_probe(path: &Path) -> io::Result<()> {
        let value = ea::get(path, PROBE_NAME)?;
        if value.as_deref() == Some(PROBE_VALUE) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "expected {PROBE_NAME} with the original bytes, got {value:?}"
        )))
    }

    fn with_ctrl_c(program: &OsStr, arguments: &[OsString]) -> io::Result<ExitCode> {
        console::accept_interrupts()?;
        let status = Command::new(program).args(arguments).status()?;
        // An exit code past a byte would lose what does not fit.
        std::process::exit(status.code().unwrap_or(1));
    }
}
