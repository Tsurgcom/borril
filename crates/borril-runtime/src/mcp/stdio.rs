use super::{
    LEGACY_VERSION, MAX_MESSAGE_BYTES, MAX_QUEUED_CALLS, McpError, McpServerConfig, McpTransport,
    check_legacy_initialized, client_info, protocol, response_value,
};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

pub(super) struct StdioSession {
    requests: mpsc::Sender<Call>,
    shutdown: CancellationToken,
}

struct Call {
    method: String,
    params: Value,
    deadline: Instant,
    cancel: CancellationToken,
    reply: oneshot::Sender<Result<Value, McpError>>,
}

impl StdioSession {
    pub(super) async fn open(
        config: &McpServerConfig,
        deadline: Instant,
    ) -> Result<Self, McpError> {
        let mut connection = Connection::spawn(config)?;
        let cancelled = CancellationToken::new();
        let initialized = connection
            .request(
                "initialize",
                json!({
                    "protocolVersion": LEGACY_VERSION,
                    "capabilities": {},
                    "clientInfo": client_info()
                }),
                deadline,
                &cancelled,
            )
            .await?;
        check_legacy_initialized(&initialized)?;
        connection
            .write(
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                deadline,
            )
            .await?;
        let (requests, inbox) = mpsc::channel(MAX_QUEUED_CALLS);
        let shutdown = CancellationToken::new();
        tokio::spawn(connection.serve(inbox, shutdown.clone()));
        Ok(Self { requests, shutdown })
    }

    pub(super) fn alive(&self) -> bool {
        !self.shutdown.is_cancelled() && !self.requests.is_closed()
    }

    pub(super) fn close(&self) {
        self.shutdown.cancel();
    }

    pub(super) async fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        if !self.alive() {
            return Err(McpError::Closed);
        }
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let (reply, result) = oneshot::channel();
        let abandoned = CancellationToken::new();
        let _guard = abandoned.clone().drop_guard();
        self.requests
            .try_send(Call {
                method: method.into(),
                params,
                deadline,
                cancel: abandoned,
                reply,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => McpError::Busy,
                mpsc::error::TrySendError::Closed(_) => McpError::Closed,
            })?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            result = timeout_at(deadline, result) => match result {
                Ok(Ok(value)) => value,
                Ok(Err(_)) => Err(McpError::Closed),
                Err(_) => Err(McpError::Timeout),
            },
        }
    }
}

struct Group(Option<rustix::process::Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

struct Connection {
    _group: Group,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    partial: Vec<u8>,
    next_id: u64,
    usable: bool,
}

impl Connection {
    fn spawn(config: &McpServerConfig) -> Result<Self, McpError> {
        let McpTransport::Stdio {
            program,
            args,
            current_dir,
            env,
            inherit_stderr,
        } = &config.transport
        else {
            return Err(McpError::Configuration("not a stdio server".into()));
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(env)
            .kill_on_drop(true)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if *inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        if let Some(directory) = current_dir {
            command.current_dir(directory);
        }
        let mut child = command.spawn()?;
        let group = Group(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
        );
        let input = child
            .stdin
            .take()
            .ok_or_else(|| protocol("missing subprocess stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| protocol("missing subprocess stdout"))?;
        Ok(Self {
            _group: group,
            child,
            input,
            output: BufReader::new(output),
            partial: Vec::new(),
            next_id: 1,
            usable: true,
        })
    }

    async fn serve(mut self, mut inbox: mpsc::Receiver<Call>, shutdown: CancellationToken) {
        loop {
            let call = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                call = inbox.recv() => match call {
                    Some(call) => call,
                    None => break,
                },
                received = self.read() => {
                    let Ok(message) = received else { break };
                    let deadline = Instant::now() + Duration::from_millis(250);
                    match self.service_server_message(&message, deadline).await {
                        Ok(true) => continue,
                        Ok(false) if message.get("id").and_then(Value::as_u64)
                            .is_some_and(|id| id < self.next_id) => continue,
                        _ => break,
                    }
                }
            };
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                result = self.request(&call.method, call.params, call.deadline, &call.cancel) => result,
            };
            let _ = call.reply.send(result);
            if !self.usable {
                break;
            }
        }
        inbox.close();
        drop(inbox);
        drop(self.input);
        if timeout(Duration::from_millis(250), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| protocol("request ID space exhausted"))?;
        self.write(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            deadline,
        )
        .await?;
        loop {
            let received = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(McpError::Cancelled),
                message = timeout_at(deadline, self.read()) => match message {
                    Ok(message) => message,
                    Err(_) => Err(McpError::Timeout),
                }
            };
            let message = match received {
                Ok(message) => message,
                Err(error @ (McpError::Cancelled | McpError::Timeout)) => {
                    let reason = if matches!(error, McpError::Timeout) {
                        "request timeout"
                    } else {
                        "request cancelled"
                    };
                    if method != "initialize" {
                        let _ = self.write(
                            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id, "reason": reason}}),
                            Instant::now() + Duration::from_millis(100),
                        ).await;
                    }
                    return Err(error);
                }
                Err(error) => {
                    self.usable = false;
                    return Err(error);
                }
            };
            if self.service_server_message(&message, deadline).await? {
                continue;
            }
            match message.get("id").and_then(Value::as_u64) {
                Some(received_id) if received_id < id => continue,
                Some(received_id) if received_id == id => return response_value(message),
                _ => {
                    self.usable = false;
                    return Err(protocol("response ID does not match the pending request"));
                }
            }
        }
    }

    async fn service_server_message(
        &mut self,
        message: &Value,
        deadline: Instant,
    ) -> Result<bool, McpError> {
        let Some(method) = message.get("method") else {
            return Ok(false);
        };
        let Some(method) = method.as_str() else {
            self.usable = false;
            return Err(protocol("server message method must be a string"));
        };
        if let Some(id) = message.get("id") {
            if !id.is_string() && id.as_i64().is_none() && id.as_u64().is_none() {
                self.usable = false;
                return Err(protocol("server request ID must be an integer or a string"));
            }
            let response = if method == "ping" {
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
            };
            self.write(response, deadline).await?;
        }
        Ok(true)
    }

    async fn write(&mut self, value: Value, deadline: Instant) -> Result<(), McpError> {
        let mut bytes = serde_json::to_vec(&value)?;
        if bytes.len() >= MAX_MESSAGE_BYTES {
            return Err(protocol("outbound frame exceeds the byte limit"));
        }
        bytes.push(b'\n');
        let written = timeout_at(deadline, async {
            self.input.write_all(&bytes).await?;
            self.input.flush().await
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.usable = false;
                Err(error.into())
            }
            Err(_) => {
                self.usable = false;
                Err(McpError::Timeout)
            }
        }
    }

    async fn read(&mut self) -> Result<Value, McpError> {
        loop {
            let chunk = self.output.fill_buf().await?;
            if chunk.is_empty() {
                return Err(McpError::Closed);
            }
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let length = newline.map_or(chunk.len(), |index| index + 1);
            if self.partial.len() + length > MAX_MESSAGE_BYTES {
                return Err(protocol("inbound frame exceeds the byte limit"));
            }
            self.partial.extend_from_slice(&chunk[..length]);
            self.output.consume(length);
            if newline.is_some() {
                let message: Value = serde_json::from_slice(&self.partial)?;
                self.partial.clear();
                if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                    return Err(protocol("received a non-JSON-RPC 2.0 frame"));
                }
                return Ok(message);
            }
        }
    }
}
