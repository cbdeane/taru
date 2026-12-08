use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::{ExecutionPolicy, ExecutionRequirement, ExecutorError};

pub(super) const MAX_REQUEST: usize = 64 * 1024;
pub(super) const MAX_RESPONSE: usize = 512 * 1024;
pub(super) const MAX_WORKER_ARGUMENTS: usize = 8192;

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Ping,
    Inspect {
        profile: String,
        worker: Option<String>,
    },
    CheckShell {
        profile: String,
        requirements: Vec<ExecutionRequirement>,
    },
    Run {
        profile: String,
        command: String,
    },
    RunShared {
        profile: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_resource: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requirements: Vec<ExecutionRequirement>,
    },
    CheckWorker {
        worker: String,
        profile: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requirements: Vec<ExecutionRequirement>,
    },
    RunWorker {
        worker: String,
        profile: String,
        arguments: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requirements: Vec<ExecutionRequirement>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Response {
    Ready,
    SharedReady,
    Policy(Box<ExecutionPolicy>),
    Output(Output),
    Error { reason: String },
}

#[derive(Deserialize, Serialize)]
pub(super) struct Output {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub(super) async fn read<T: DeserializeOwned>(
    stream: &mut UnixStream,
    max_bytes: usize,
) -> Result<T, ExecutorError> {
    let length = stream.read_u32().await? as usize;
    if length > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "executor frame too large").into());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) async fn write(
    stream: &mut UnixStream,
    value: &impl Serialize,
) -> Result<(), ExecutorError> {
    let bytes = serde_json::to_vec(value)?;
    let length = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "executor frame too large"))?;
    stream.write_u32(length).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}
