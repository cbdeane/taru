//! Serves the fixed `workspace` profile for `AgentBuilder::shell`.

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [socket, bwrap, busybox, workspace] = args.as_slice() else {
        return Err("usage: workspace_executor SOCKET BWRAP STATIC_BUSYBOX WORKSPACE".into());
    };
    taru::executor::serve_workspace(socket, bwrap, busybox, workspace).await?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("workspace_executor requires Linux");
    std::process::ExitCode::FAILURE
}
