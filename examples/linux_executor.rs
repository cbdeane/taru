//! Standalone Linux confinement prototype. See §8.3 of the engineering spec.

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    /// All host paths are supplied by the trusted launcher, never by the script.
    fn isolated_shell(
        bwrap: &Path,
        busybox: &Path,
        script: &Path,
        input: &Path,
        scratch: &Path,
    ) -> Command {
        let mut command = Command::new(bwrap);
        command
            .stdin(Stdio::null())
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--unshare-net",
                "--unshare-ipc",
                "--unshare-uts",
                "--disable-userns",
                "--cap-drop",
                "ALL",
                "--new-session",
                "--die-with-parent",
                "--clearenv",
                "--ro-bind",
            ])
            .arg(busybox)
            .args(["/bin/busybox", "--ro-bind"])
            .arg(script)
            .args(["/script", "--ro-bind"])
            .arg(input)
            .args(["/input", "--bind"])
            .arg(scratch)
            .args([
                "/scratch",
                "--remount-ro",
                "/",
                "--chdir",
                "/scratch",
                "--",
                "/bin/busybox",
                "sh",
                "/script",
            ]);
        command
    }

    pub fn run() -> io::Result<std::process::ExitStatus> {
        let mut args = std::env::args_os().skip(1);
        let paths: Vec<OsString> = args.by_ref().take(5).collect();
        let [bwrap, busybox, script, input, scratch] = paths.as_slice() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: linux_executor BWRAP STATIC_BUSYBOX SCRIPT INPUT SCRATCH [SCRIPT_ARGS...]",
            ));
        };
        isolated_shell(
            &checked_path(Path::new(bwrap), false)?,
            &checked_path(Path::new(busybox), false)?,
            &checked_path(Path::new(script), false)?,
            &checked_path(Path::new(input), false)?,
            &checked_path(Path::new(scratch), true)?,
        )
        .args(args)
        .status()
    }

    fn checked_path(path: &Path, directory: bool) -> io::Result<PathBuf> {
        let resolved = path.canonicalize()?;
        let metadata = resolved.metadata()?;
        let matches = if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        };
        if matches {
            return Ok(resolved);
        }
        let expected = if directory {
            "directory"
        } else {
            "regular file"
        };
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: expected a {expected}", path.display()),
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::net::{Ipv4Addr, TcpListener};

        struct Fixture(PathBuf);

        impl Fixture {
            fn new() -> Self {
                let root =
                    std::env::temp_dir().join(format!("taru-executor-{}", uuid::Uuid::new_v4()));
                fs::create_dir(&root).unwrap();
                Self(root)
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn executable(name: &str) -> PathBuf {
            PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")))
        }

        #[test]
        #[ignore = "requires Bubblewrap, static BusyBox, and Linux user namespaces"]
        fn isolates_script_and_child_and_fails_closed() {
            let bwrap = executable("TARU_TEST_BWRAP");
            let busybox = executable("TARU_TEST_BUSYBOX");
            let fixture = Fixture::new();
            let input = fixture.0.join("input.txt");
            let private = fixture.0.join("private.txt");
            let scratch = fixture.0.join("scratch");
            let script = fixture.0.join("probe.sh");
            fs::write(&input, "approved input\n").unwrap();
            fs::write(&private, "private fixture\n").unwrap();
            fs::create_dir(&scratch).unwrap();

            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let port = address.port().to_string();
            assert!(
                Command::new(&busybox)
                    .args(["nc", "-z", "-w", "1", "127.0.0.1", &port])
                    .status()
                    .unwrap()
                    .success(),
                "the same probe must reach the listener outside the sandbox"
            );

            fs::write(
                &script,
                r#"
set -eu
test -z "${TARU_TEST_CREDENTIAL+x}"
if /bin/busybox cat "$1"; then exit 9; fi
if (printf overwrite > /input); then exit 10; fi
if (printf overwrite > /outside-scratch); then exit 11; fi
if /bin/busybox nc -z -w 1 127.0.0.1 "$2"; then exit 12; else test "$?" -eq 1; fi
/bin/busybox sh -ec '
    if /bin/busybox cat "$1"; then exit 9; fi
    test -z "${TARU_TEST_CREDENTIAL+x}"
    if /bin/busybox nc -z -w 1 127.0.0.1 "$2"; then exit 13; else test "$?" -eq 1; fi
    /bin/busybox cat /input > /scratch/result
' child "$@"
"#,
            )
            .unwrap();

            let output = isolated_shell(&bwrap, &busybox, &script, &input, &scratch)
                .env("TARU_TEST_CREDENTIAL", "host-only fixture")
                .arg(&private)
                .arg(&port)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(scratch.join("result")).unwrap(),
                "approved input\n"
            );
            assert_eq!(fs::read_to_string(&input).unwrap(), "approved input\n");

            fs::write(&script, "printf launched > /scratch/launched\n").unwrap();
            let output = isolated_shell(
                &bwrap,
                &busybox,
                &script,
                &fixture.0.join("missing"),
                &scratch,
            )
            .output()
            .unwrap();
            assert!(!output.status.success());
            assert!(!scratch.join("launched").exists());
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::run() {
        Ok(status) => std::process::ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(error) => {
            eprintln!("linux_executor: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("linux_executor requires Linux");
    std::process::ExitCode::FAILURE
}
