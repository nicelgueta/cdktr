use async_trait::async_trait;
use cdktr_core::models::{FlowExecutionResult, traits};
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use tokio::{process::Command, sync::mpsc::Sender};

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct SubprocessTask {
    pub cmd: String,
    pub args: Vec<String>,
}

#[async_trait]
impl traits::Executor for SubprocessTask {
    async fn run(
        &self,
        stdout_tx: Sender<String>,
        stderr_tx: Sender<String>,
    ) -> FlowExecutionResult {
        let mut cmd = Command::new(&self.cmd);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.args(self.args.clone());

        let child_process = cmd.spawn();

        match child_process {
            Ok(child) => super::run_child(child, stdout_tx, stderr_tx).await,
            Err(e) => {
                // check for errors starting up the process
                let error_msg = e.to_string();
                FlowExecutionResult::CRASHED(format!(
                    "Failed to start child process: {}",
                    &error_msg
                ))
            }
        }
    }
}
