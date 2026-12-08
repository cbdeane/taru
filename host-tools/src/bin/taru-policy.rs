use std::{path::Path, process::ExitCode};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [command, rest @ ..] if command == "serve" => taru_host_tools::service::serve(rest).await,
        [command, socket] if command == "pending" || command == "open-session" || command == "close-session" => {
            taru_host_tools::service::review(Path::new(socket), command.to_str().unwrap(), None)
        }
        [command, socket, id] if command == "approve" || command == "approve-for-session" || command == "deny" || command == "revoke" => {
            taru_host_tools::service::review(Path::new(socket), command.to_str().unwrap(), id.to_str())
        }
        [command, pins, group, decision] if command == "register" && (decision == "allow" || decision == "deny") => {
            taru_host_tools::policy(Path::new(pins), decision.to_str().unwrap(), Path::new(group))
        }
        [command, pins, group] if command == "inspect" || command == "retire" => {
            taru_host_tools::policy(Path::new(pins), command.to_str().unwrap(), Path::new(group))
        }
        _ => Err("usage: taru-policy pending|open-session|close-session SOCKET | taru-policy approve|approve-for-session|deny|revoke SOCKET UUID | taru-policy register PIN_DIR CGROUP allow|deny | taru-policy inspect|retire PIN_DIR CGROUP".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("taru-policy: {error}");
            ExitCode::FAILURE
        }
    }
}
