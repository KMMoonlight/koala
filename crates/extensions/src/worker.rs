//! Serialized newline-delimited JSON requests for opt-in persistent extensions.
use super::Response;
use std::io;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

pub(super) struct Worker {
    group: koala_process::ProcessGroup,
    child: koala_process::ManagedChild,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Worker {
    pub fn start(mut command: Command) -> io::Result<Self> {
        command.stderr(std::process::Stdio::null());
        let (mut child, group) = koala_process::spawn(command)?;
        let stdin = child
            .stdin()
            .take()
            .ok_or_else(|| io::Error::other("missing stdin"))?;
        let stdout = child
            .stdout()
            .take()
            .ok_or_else(|| io::Error::other("missing stdout"))?;
        Ok(Self {
            group,
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    pub fn exited(&mut self) -> io::Result<bool> {
        if self.child.try_wait()?.is_some() {
            self.group.completed();
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn request(&mut self, data: &[u8]) -> io::Result<Response> {
        self.stdin.write_all(data).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        let mut frame = Vec::new();
        (&mut self.stdout)
            .take(1_048_577)
            .read_until(b'\n', &mut frame)
            .await?;
        if frame.len() > 1_048_576 || frame.last() != Some(&b'\n') {
            return Err(io::Error::other(
                "missing or oversized extension response frame",
            ));
        }
        serde_json::from_slice(&frame).map_err(io::Error::other)
    }
}
