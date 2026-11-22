use async_trait::async_trait;
use cdktr_core::models::{FlowExecutionResult, traits};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Child,
    sync::mpsc::Sender,
};

mod subprocess;
mod uv_python;

pub use subprocess::SubprocessTask;
pub use uv_python::UvPythonTask;

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub enum ExecutableTask {
    Subprocess(SubprocessTask),
    UvPython(UvPythonTask),
}

#[async_trait]
impl traits::Executor for ExecutableTask {
    async fn run(
        &self,
        stdout_tx: Sender<String>,
        stderr_tx: Sender<String>,
    ) -> FlowExecutionResult {
        match &self {
            ExecutableTask::Subprocess(sptask) => sptask.run(stdout_tx, stderr_tx).await,
            ExecutableTask::UvPython(uvptask) => uvptask.run(stdout_tx, stderr_tx).await,
        }
    }
}

/// Forward every line of `stream` to `tx` until EOF.
///
/// Invalid UTF-8 is replaced lossily rather than aborting, and if the
/// receiver has gone away the stream is still drained so the child never
/// blocks on a full pipe.
async fn forward_lines<R: AsyncRead + Unpin>(stream: R, tx: Sender<String>) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    let mut receiver_alive = true;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if !receiver_alive {
                    continue;
                }
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                if tx.send(line).await.is_err() {
                    receiver_alive = false;
                }
            }
            Err(e) => {
                log::warn!("Error reading child process output: {}", e);
                break;
            }
        }
    }
}

/// Stream a spawned child's stdout and stderr concurrently (so neither pipe
/// can fill and deadlock the child) and wait for it to exit.
pub(crate) async fn run_child(
    mut child: Child,
    stdout_tx: Sender<String>,
    stderr_tx: Sender<String>,
) -> FlowExecutionResult {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_fut = async {
        if let Some(s) = stdout {
            forward_lines(s, stdout_tx).await
        }
    };
    let stderr_fut = async {
        if let Some(s) = stderr {
            forward_lines(s, stderr_tx).await
        }
    };
    tokio::join!(stdout_fut, stderr_fut);
    match child.wait().await {
        Ok(exit_status) if exit_status.success() => FlowExecutionResult::SUCCESS,
        Ok(exit_status) => FlowExecutionResult::FAILURE(format!("Process failed ({exit_status})")),
        Err(e) => FlowExecutionResult::CRASHED(format!("Process failed to exit cleanly - {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::{process::Command, sync::mpsc, time::timeout};

    fn sh(script: &str) -> Child {
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Collect everything from both channels while the child runs.
    async fn run_and_collect(child: Child) -> (FlowExecutionResult, usize, usize) {
        let (out_tx, mut out_rx) = mpsc::channel(32);
        let (err_tx, mut err_rx) = mpsc::channel(32);
        let run = tokio::spawn(run_child(child, out_tx, err_tx));
        let (mut n_out, mut n_err) = (0, 0);
        let (mut out_open, mut err_open) = (true, true);
        while out_open || err_open {
            tokio::select! {
                m = out_rx.recv(), if out_open => match m { Some(_) => n_out += 1, None => out_open = false },
                m = err_rx.recv(), if err_open => match m { Some(_) => n_err += 1, None => err_open = false },
            }
        }
        (run.await.unwrap(), n_out, n_err)
    }

    #[tokio::test]
    async fn test_large_stderr_before_stdout_closes_does_not_deadlock() {
        // ~1 MB to stderr while stdout is still open, then a stdout line
        let child = sh("head -c 1048576 /dev/zero | tr '\\0' 'x' | fold -w 1024 >&2; echo done");
        let (res, n_out, n_err) = timeout(Duration::from_secs(20), run_and_collect(child))
            .await
            .expect("child output handling deadlocked");
        assert_eq!(res, FlowExecutionResult::SUCCESS);
        assert_eq!(n_out, 1);
        assert_eq!(n_err, 1024);
    }

    #[tokio::test]
    async fn test_invalid_utf8_does_not_panic() {
        let child = sh("printf 'ok\\n\\377\\376bad\\n'");
        let (res, n_out, _) = run_and_collect(child).await;
        assert_eq!(res, FlowExecutionResult::SUCCESS);
        assert_eq!(n_out, 2);
    }

    #[tokio::test]
    async fn test_dropped_receiver_does_not_panic() {
        let (out_tx, out_rx) = mpsc::channel(1);
        let (err_tx, err_rx) = mpsc::channel(1);
        drop(out_rx);
        drop(err_rx);
        let res = timeout(
            Duration::from_secs(10),
            run_child(sh("seq 1 10000; seq 1 10000 >&2"), out_tx, err_tx),
        )
        .await
        .expect("hung with dropped receivers");
        assert_eq!(res, FlowExecutionResult::SUCCESS);
    }

    #[tokio::test]
    async fn test_nonzero_exit_is_failure() {
        let (res, _, _) = run_and_collect(sh("exit 3")).await;
        assert!(matches!(res, FlowExecutionResult::FAILURE(_)));
    }
}
