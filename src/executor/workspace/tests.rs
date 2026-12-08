use std::cell::Cell;

use super::*;
use crate::ExecutionRequirement;
use tokio::net::UnixStream;

struct ChangingPolicy<'a>(&'a Cell<bool>);

impl SharedShellPolicy for ChangingPolicy<'_> {
    fn verify(&self) -> Result<(), ExecutorError> {
        Ok(())
    }

    fn cleanup(&self) -> Result<(), ExecutorError> {
        Ok(())
    }

    async fn prepare(&self, _: &str, _: Option<&str>) -> Result<ManagedShell, ExecutorError> {
        panic!("an incompatible shell must be rejected before preparation");
    }

    fn worker(&self, _: &str, _: &str) -> Result<Arc<Path>, ExecutorError> {
        Ok(Arc::from(Path::new("/unused")))
    }

    fn check_requirements(
        &self,
        _: &str,
        _: bool,
        requirements: &[ExecutionRequirement],
    ) -> Result<(), ExecutorError> {
        assert_eq!(requirements, &[ExecutionRequirement::NoNetwork]);
        if self.0.get() {
            Ok(())
        } else {
            Err(ExecutorError::Rejected(
                "profile is no longer offline".into(),
            ))
        }
    }
}

#[tokio::test]
async fn shared_launch_checks_requirements_again_after_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("broker.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let helper = std::env::current_exe().unwrap();
    let offline = Cell::new(true);
    // SAFETY: geteuid has no arguments.
    let uid = unsafe { libc::geteuid() };
    let broker = serve_shared_workspace(
        listener,
        uid,
        &helper,
        &helper,
        dir.path(),
        ChangingPolicy(&offline),
    );
    let client = async {
        let request = async |message: Request| {
            let mut stream = UnixStream::connect(&socket).await.unwrap();
            protocol::write(&mut stream, &message).await.unwrap();
            protocol::read::<Response>(&mut stream, protocol::MAX_RESPONSE)
                .await
                .unwrap()
        };
        assert!(matches!(
            request(Request::CheckShell {
                profile: "workspace".into(),
                requirements: vec![ExecutionRequirement::NoNetwork],
            })
            .await,
            Response::SharedReady
        ));
        assert!(matches!(
            request(Request::CheckWorker {
                profile: "offline".into(),
                worker: "formatter".into(),
                requirements: vec![ExecutionRequirement::NoNetwork],
            })
            .await,
            Response::SharedReady
        ));
        offline.set(false);
        assert!(matches!(request(Request::RunShared {
            profile: "workspace".into(),
            command: ":".into(),
            read_resource: None,
            requirements: vec![ExecutionRequirement::NoNetwork],
        }).await, Response::Error { reason } if reason == "profile is no longer offline"));
        assert!(matches!(request(Request::RunWorker {
            profile: "offline".into(),
            worker: "formatter".into(),
            arguments: "{}".into(),
            requirements: vec![ExecutionRequirement::NoNetwork],
        }).await, Response::Error { reason } if reason == "profile is no longer offline"));
    };
    tokio::select! {
        result = broker => panic!("broker stopped: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), client) => result.unwrap(),
    }
}
