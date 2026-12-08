use std::{path::Path, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [command, pins, managed, fixture] if command == "install" => {
            taru_host_tools::initialize(Path::new(pins), Path::new(managed), Path::new(fixture))
        }
        [command, pins] if command == "verify" => taru_host_tools::verify(Path::new(pins)),
        _ => Err(
            "usage: taru-init install PIN_DIR MANAGED_CGROUP FIXTURE | taru-init verify PIN_DIR"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("taru-init: {error}");
            ExitCode::FAILURE
        }
    }
}
