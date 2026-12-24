use borril_kernel::InstanceId;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: &str = "0.19";

pub const MIN_PROTOCOL_VERSION: &str = "0.15";

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// JSON-RPC error code for a command that waits for a person to confirm it.
pub const CONFIRMATION_REQUIRED: i32 = -32008;

/// JSON-RPC error code for the connection's request queue is full; retry after `data.retry_after_ms`.
pub const OVERLOADED_CODE: i32 = -32009;

/// JSON-RPC error code for an idempotency key already belongs to a different request; `data.turn_id` names the original turn.
pub const IDEMPOTENCY_CONFLICT_CODE: i32 = -32010;

/// JSON-RPC error code for an interaction was already answered; `data` names who answered, the decision and the resumed turn.
pub const ALREADY_ANSWERED_CODE: i32 = -32011;

/// JSON-RPC error code for an interaction is unknown, stale or not pending on this instance.
pub const INTERACTION_NOT_PENDING_CODE: i32 = -32012;

/// JSON-RPC error code for a method the connection's role may not call.
pub const ROLE_FORBIDDEN_CODE: i32 = -32013;

/// JSON-RPC error code for a callback whose host is not connected, or left before it replied.
pub const HOST_DISCONNECTED_CODE: i32 = -32001;

/// JSON-RPC error code for a request outside the keys a scoped connection declared at hello.
pub const OUT_OF_SCOPE_CODE: i32 = -32014;

/// JSON-RPC error code for a cursor past the instance's latest durable event.
pub const CURSOR_INVALID_CODE: i32 = -32015;

/// JSON-RPC error code for a cursor below the oldest durable event the instance still holds.
pub const CURSOR_EXPIRED_CODE: i32 = -32016;

const INITIAL_BODY_CAPACITY: usize = 8 * 1024;

const INITIAL_FRAME_CAPACITY: usize = 512;

const FRAME_HEADER_BYTES: usize = 4;

const MAX_PROBED_FIELDS: usize = 256;

pub const DEFAULT_FRAME_BODY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum WireError {
    #[error("connection closed cleanly")]
    Eof,
    #[error("truncated frame length header (peer disconnected mid-frame)")]
    TruncatedHeader,
    #[error("truncated frame body (expected {expected} bytes, got {received})")]
    TruncatedBody { expected: usize, received: usize },
    #[error("timed out reading frame body")]
    ReadTimeout,
    #[error("frame length {0} exceeds max allowed {MAX_FRAME_BYTES} bytes")]
    FrameTooLarge(usize),
    #[error("empty zero-length frame")]
    EmptyFrame,
    #[error("invalid JSON-RPC envelope: {0}")]
    InvalidEnvelope(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

impl WireError {
    pub fn is_recoverable_parse_error(&self) -> bool {
        matches!(self, Self::Json(_) | Self::InvalidEnvelope(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn parse_error(msg: impl Into<String>) -> Self {
        Self {
            code: -32700,
            message: msg.into(),
            data: None,
        }
    }

    pub fn invalid_request(msg: impl Into<String>) -> Self {
        Self {
            code: -32600,
            message: msg.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("unknown RPC method '{method}'"),
            data: None,
        }
    }

    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: msg.into(),
            data: None,
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: msg.into(),
            data: None,
        }
    }

    pub fn host_disconnected() -> Self {
        Self {
            code: HOST_DISCONNECTED_CODE,
            message: "host peer disconnected before completing callback".into(),
            data: None,
        }
    }

    pub(crate) fn not_in_pool(pool: &str, needs: &[crate::pool::PoolItem]) -> Self {
        let needed: Vec<String> = needs.iter().map(|item| item.label()).collect();
        Self {
            message: format!(
                "no connected member of host pool '{pool}' serves the current {}",
                needed.join(" and ")
            ),
            ..Self::host_disconnected()
        }
    }

    pub fn validation(msg: impl Into<String>) -> Self {
        Self {
            code: -32002,
            message: msg.into(),
            data: None,
        }
    }

    pub fn response_too_large(msg: impl Into<String>) -> Self {
        Self {
            code: -32003,
            message: msg.into(),
            data: None,
        }
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            code: -32004,
            message: msg.into(),
            data: None,
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            code: -32005,
            message: msg.into(),
            data: None,
        }
    }

    pub fn daily_spend_limit(msg: impl Into<String>, data: Value) -> Self {
        Self {
            code: -32007,
            message: msg.into(),
            data: Some(data),
        }
    }

    /// The command waits for a person to confirm it; `data` is the
    /// [`ConfirmationRequired`](borril_runtime::ConfirmationRequired) with its dialog.
    pub fn confirmation_required(msg: impl Into<String>, data: Value) -> Self {
        Self {
            code: CONFIRMATION_REQUIRED,
            message: msg.into(),
            data: Some(data),
        }
    }

    pub fn with_code(code: i32, msg: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: msg.into(),
            data: Some(data),
        }
    }

    /// The connection already has as many requests running and queued as it may.
    pub fn overloaded(msg: impl Into<String>, data: Value) -> Self {
        Self {
            code: OVERLOADED_CODE,
            message: msg.into(),
            data: Some(data),
        }
    }

    /// The cursor is past the newest event the instance has stored.
    pub fn cursor_invalid(msg: impl Into<String>, data: Value) -> Self {
        Self {
            code: CURSOR_INVALID_CODE,
            message: msg.into(),
            data: Some(data),
        }
    }

    /// The events after the cursor are gone: erased with an earlier instance of the id, or
    /// pruned.
    pub fn cursor_expired(msg: impl Into<String>, data: Value) -> Self {
        Self {
            code: CURSOR_EXPIRED_CODE,
            message: msg.into(),
            data: Some(data),
        }
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self {
            code: -32006,
            message: msg.into(),
            data: None,
        }
    }
}

pub fn parse_protocol_version(v: &str) -> Result<(u32, u32), RpcError> {
    let Some((maj, min)) = v.split_once('.') else {
        return Err(RpcError::validation(format!(
            "invalid protocol_version '{v}': expected 'MAJOR.MINOR'"
        )));
    };
    let major = maj.parse::<u32>().map_err(|_| {
        RpcError::validation(format!(
            "invalid protocol_version '{v}': expected numeric MAJOR.MINOR"
        ))
    })?;
    let minor = min.parse::<u32>().map_err(|_| {
        RpcError::validation(format!(
            "invalid protocol_version '{v}': expected numeric MAJOR.MINOR"
        ))
    })?;
    Ok((major, minor))
}

/// Returns whether a negotiated `version` is `minimum` or later. A version that does not parse
/// is treated as older than every minimum.
pub fn version_at_least(version: &str, minimum: &str) -> bool {
    match (
        parse_protocol_version(version),
        parse_protocol_version(minimum),
    ) {
        (Ok(have), Ok(need)) => have >= need,
        _ => false,
    }
}

pub const MAX_PRINCIPAL_CHARS: usize = 256;

/// Checks a request's `principal` member: absent, or a non-empty string of at most 256
/// characters with no control characters.
pub fn parse_principal(principal: Option<Value>) -> Result<Option<String>, RpcError> {
    match principal {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(p))
            if !p.is_empty()
                && p.chars().count() <= MAX_PRINCIPAL_CHARS
                && !p.chars().any(char::is_control) =>
        {
            Ok(Some(p))
        }
        Some(_) => Err(RpcError::invalid_params(format!(
            "'principal' must be a non-empty string of at most {MAX_PRINCIPAL_CHARS} characters \
             with no control characters"
        ))),
    }
}

pub fn negotiate_protocol_version(
    requested: &str,
    min_version: Option<&str>,
    max_version: Option<&str>,
) -> Result<String, RpcError> {
    let server_min = parse_protocol_version(MIN_PROTOCOL_VERSION)?;
    let server_max = parse_protocol_version(PROTOCOL_VERSION)?;

    let (client_min, client_max) = match (min_version, max_version) {
        (Some(lo), Some(hi)) => (parse_protocol_version(lo)?, parse_protocol_version(hi)?),
        (Some(lo), None) => (
            parse_protocol_version(lo)?,
            parse_protocol_version(requested)?,
        ),
        (None, Some(hi)) => (
            parse_protocol_version(requested)?,
            parse_protocol_version(hi)?,
        ),
        (None, None) => {
            let v = parse_protocol_version(requested)?;
            (v, v)
        }
    };

    if client_min > client_max {
        return Err(RpcError::validation(format!(
            "invalid protocol version range: min '{}.{}' > max '{}.{}'",
            client_min.0, client_min.1, client_max.0, client_max.1
        )));
    }

    if client_max.0 != server_max.0 || client_min.0 != server_min.0 {
        return Err(RpcError::validation(format!(
            "unsupported protocol_version '{requested}'; daemon supports '{MIN_PROTOCOL_VERSION}'..='{PROTOCOL_VERSION}'"
        )));
    }

    let negotiated_min = client_min.1.max(server_min.1);
    let negotiated_max = client_max.1.min(server_max.1);
    if negotiated_min > negotiated_max {
        return Err(RpcError::validation(format!(
            "unsupported protocol_version '{requested}'; daemon supports '{MIN_PROTOCOL_VERSION}'..='{PROTOCOL_VERSION}'"
        )));
    }

    Ok(format!("{}.{}", server_max.0, negotiated_max))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcMessage {
    #[serde(default = "default_jsonrpc")]
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<Value>,
}

fn default_jsonrpc() -> String {
    "2.0".to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireFrame {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Response {
        id: Value,
        result: Result<Value, RpcError>,
    },
    Notification {
        method: String,
        params: Value,
    },
}

impl WireFrame {
    pub fn request(id: impl Into<Value>, method: impl Into<String>, params: Value) -> Self {
        Self::Request {
            id: id.into(),
            method: method.into(),
            params,
        }
    }

    pub fn ok_response(id: Value, result: Value) -> Self {
        Self::Response {
            id,
            result: Ok(result),
        }
    }

    pub fn err_response(id: Value, err: RpcError) -> Self {
        Self::Response {
            id,
            result: Err(err),
        }
    }

    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Self::Notification {
            method: method.into(),
            params,
        }
    }

    pub fn into_rpc_message(self) -> RpcMessage {
        match self {
            Self::Request { id, method, params } => RpcMessage {
                jsonrpc: "2.0".into(),
                id: Some(id),
                method: Some(method),
                params: Some(params),
                result: None,
                error: None,
                principal: None,
            },
            Self::Response { id, result } => match result {
                Ok(val) => RpcMessage {
                    jsonrpc: "2.0".into(),
                    id: Some(id),
                    method: None,
                    params: None,
                    result: Some(val),
                    error: None,
                    principal: None,
                },
                Err(err) => RpcMessage {
                    jsonrpc: "2.0".into(),
                    id: Some(id),
                    method: None,
                    params: None,
                    result: None,
                    error: Some(err),
                    principal: None,
                },
            },
            Self::Notification { method, params } => RpcMessage {
                jsonrpc: "2.0".into(),
                id: None,
                method: Some(method),
                params: Some(params),
                result: None,
                error: None,
                principal: None,
            },
        }
    }

    pub fn from_rpc_message(msg: RpcMessage) -> Result<Self, WireError> {
        match (msg.id, msg.method) {
            (Some(id), Some(method)) => Ok(Self::Request {
                id,
                method,
                params: msg.params.unwrap_or_else(|| serde_json::json!({})),
            }),
            (None, Some(method)) => Ok(Self::Notification {
                method,
                params: msg.params.unwrap_or_else(|| serde_json::json!({})),
            }),
            (Some(id), None) => {
                if let Some(err) = msg.error {
                    Ok(Self::Response {
                        id,
                        result: Err(err),
                    })
                } else {
                    Ok(Self::Response {
                        id,
                        result: Ok(msg.result.unwrap_or(Value::Null)),
                    })
                }
            }
            (None, None) => {
                if let Some(err) = msg.error {
                    Ok(Self::Response {
                        id: Value::Null,
                        result: Err(err),
                    })
                } else {
                    Err(WireError::InvalidEnvelope(
                        "message must have either `method` or `id`".into(),
                    ))
                }
            }
        }
    }
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<WireFrame, WireError> {
    read_frame_with_timeout(reader, None).await
}

pub async fn read_frame_with_timeout<R: AsyncRead + Unpin>(
    reader: &mut R,
    body_timeout: Option<Duration>,
) -> Result<WireFrame, WireError> {
    WireFrame::from_rpc_message(read_message_with_timeout(reader, body_timeout).await?)
}

pub async fn read_message_with_timeout<R: AsyncRead + Unpin>(
    reader: &mut R,
    body_timeout: Option<Duration>,
) -> Result<RpcMessage, WireError> {
    let mut len_buf = [0u8; 4];

    let first = reader.read(&mut len_buf[..1]).await?;
    if first == 0 {
        return Err(WireError::Eof);
    }

    let read_rest = async {
        let mut read_so_far = 1usize;
        while read_so_far < 4 {
            let n = reader.read(&mut len_buf[read_so_far..]).await?;
            if n == 0 {
                return Err(WireError::TruncatedHeader);
            }
            read_so_far += n;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            return Err(WireError::EmptyFrame);
        }
        if len > MAX_FRAME_BYTES {
            return Err(WireError::FrameTooLarge(len));
        }

        let mut body = Vec::with_capacity(len.min(INITIAL_BODY_CAPACITY));
        let mut limited = reader.take(len as u64);
        limited.read_to_end(&mut body).await?;
        if body.len() != len {
            return Err(WireError::TruncatedBody {
                expected: len,
                received: body.len(),
            });
        }
        Ok(body)
    };

    let body = match body_timeout {
        Some(dur) => tokio::time::timeout(dur, read_rest)
            .await
            .map_err(|_| WireError::ReadTimeout)??,
        None => read_rest.await?,
    };

    Ok(serde_json::from_slice(&body)?)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: WireFrame,
) -> Result<(), WireError> {
    write_message(writer, &frame.into_rpc_message()).await
}

pub(crate) async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &RpcMessage,
) -> Result<(), WireError> {
    let mut bytes = Vec::with_capacity(INITIAL_FRAME_CAPACITY);
    bytes.extend_from_slice(&[0; FRAME_HEADER_BYTES]);
    serde_json::to_writer(&mut bytes, message)?;
    let len = bytes.len() - FRAME_HEADER_BYTES;
    if len > MAX_FRAME_BYTES {
        return Err(WireError::FrameTooLarge(len));
    }
    bytes[..FRAME_HEADER_BYTES].copy_from_slice(&(len as u32).to_be_bytes());
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a request's params, naming the field when a value has the wrong type.
pub(crate) fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    T::deserialize(&params).map_err(|e| {
        let message = e.to_string();
        let field = mistyped_field::<T>(&params, &message);
        RpcError::invalid_params(if field.is_empty() {
            message
        } else {
            format!("{field}: {message}")
        })
    })
}

fn mistyped_field<T: DeserializeOwned>(params: &Value, message: &str) -> String {
    let mut field = Vec::new();
    if !["invalid type", "invalid value", "unknown variant"]
        .iter()
        .any(|kind| message.starts_with(kind))
    {
        return String::new();
    }
    let mut pointer = String::new();
    loop {
        let children: Vec<String> = match params.pointer(&pointer) {
            Some(Value::Object(map)) => map.keys().cloned().collect(),
            Some(Value::Array(items)) => (0..items.len()).map(|i| i.to_string()).collect(),
            _ => break,
        };
        if children.len() > MAX_PROBED_FIELDS {
            break;
        }
        let mut causes = children.into_iter().filter(|child| {
            let mut without = params.clone();
            match without.pointer_mut(&pointer) {
                Some(Value::Object(map)) => {
                    map.remove(child);
                }
                Some(Value::Array(items)) => {
                    items.remove(child.parse().unwrap_or_default());
                }
                _ => {}
            }
            T::deserialize(&without).map_or_else(|e| e.to_string() != message, |_| true)
        });
        let (Some(cause), None) = (causes.next(), causes.next()) else {
            break;
        };
        pointer.push('/');
        pointer.push_str(&cause.replace('~', "~0").replace('/', "~1"));
        field.push(cause);
    }
    field.join(".")
}

pub fn parse_instance_id(canonical: &str) -> Result<InstanceId, String> {
    let Some((template_id, key)) = canonical.split_once(':') else {
        return Err(format!(
            "invalid instance_id '{canonical}': expected '{{template_id}}:{{key}}'"
        ));
    };
    if template_id.is_empty() || key.is_empty() {
        return Err(format!(
            "invalid instance_id '{canonical}': template_id and key must be non-empty"
        ));
    }
    InstanceId::try_new(template_id, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn read_frame_clean_eof() {
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(err, WireError::Eof));
    }

    #[tokio::test]
    async fn read_frame_truncated_header() {
        for n in 1..=3 {
            let mut cursor = std::io::Cursor::new(vec![0u8; n]);
            let err = read_frame(&mut cursor).await.unwrap_err();
            assert!(
                matches!(err, WireError::TruncatedHeader),
                "expected TruncatedHeader for {n} bytes, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn read_frame_zero_length() {
        let mut cursor = std::io::Cursor::new(0u32.to_be_bytes().to_vec());
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(err, WireError::EmptyFrame));
    }

    #[tokio::test]
    async fn read_frame_oversized_rejected_without_allocation() {
        let too_big = (MAX_FRAME_BYTES as u32) + 1;
        let mut cursor = std::io::Cursor::new(too_big.to_be_bytes().to_vec());
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(err, WireError::FrameTooLarge(n) if n == MAX_FRAME_BYTES + 1));
    }

    #[tokio::test]
    async fn read_frame_truncated_body() {
        let mut raw = 100u32.to_be_bytes().to_vec();
        raw.extend_from_slice(b"{\"jsonrpc\"");
        let mut cursor = std::io::Cursor::new(raw);
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(
            err,
            WireError::TruncatedBody {
                expected: 100,
                received: 10
            }
        ));
    }

    #[tokio::test]
    async fn read_frame_malformed_json_and_utf8_are_recoverable() {
        let bad_json = b"{not valid json";
        let mut raw = (bad_json.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(bad_json);
        let mut cursor = std::io::Cursor::new(raw);
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(err, WireError::Json(_)));
        assert!(err.is_recoverable_parse_error());

        let bad_utf8: &[u8] = &[0xFF, 0xFE, 0xFD, 0xFC];
        let mut raw2 = (bad_utf8.len() as u32).to_be_bytes().to_vec();
        raw2.extend_from_slice(bad_utf8);
        let mut cursor2 = std::io::Cursor::new(raw2);
        let err2 = read_frame(&mut cursor2).await.unwrap_err();
        assert!(matches!(err2, WireError::Json(_)));
        assert!(err2.is_recoverable_parse_error());
    }

    #[tokio::test]
    async fn read_frame_invalid_envelope_is_recoverable() {
        let body = br#"{"jsonrpc":"2.0"}"#;
        let mut raw = (body.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(body);
        let mut cursor = std::io::Cursor::new(raw);
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(err, WireError::InvalidEnvelope(_)));
        assert!(err.is_recoverable_parse_error());
    }

    #[tokio::test]
    async fn roundtrip_request_response_notification() {
        let frames = vec![
            WireFrame::request(json!(1), "daemon.stats", json!({"x": 1})),
            WireFrame::ok_response(json!("cb_1"), json!({"ok": true})),
            WireFrame::err_response(json!(2), RpcError::validation("bad")),
            WireFrame::err_response(Value::Null, RpcError::parse_error("bad json")),
            WireFrame::notification("stream.delta", json!({"text_delta": "hi"})),
        ];

        let mut buf = Vec::new();
        for f in &frames {
            write_frame(&mut buf, f.clone()).await.unwrap();
        }

        let mut cursor = std::io::Cursor::new(buf);
        for expected in frames {
            let got = read_frame(&mut cursor).await.unwrap();
            assert_eq!(got, expected);
        }
        assert!(matches!(read_frame(&mut cursor).await, Err(WireError::Eof)));
    }

    struct CountingWriter {
        writes: usize,
        bytes: Vec<u8>,
    }

    impl AsyncWrite for CountingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_frame_leaves_in_one_write() {
        let frame = WireFrame::notification("stream.delta", json!({"text_delta": "hi"}));
        let mut writer = CountingWriter {
            writes: 0,
            bytes: Vec::new(),
        };
        write_frame(&mut writer, frame.clone()).await.unwrap();
        assert_eq!(writer.writes, 1);
        assert_eq!(
            read_frame(&mut writer.bytes.as_slice()).await.unwrap(),
            frame
        );
    }

    #[tokio::test]
    async fn write_frame_rejects_oversized_payload() {
        let huge = "A".repeat(MAX_FRAME_BYTES + 16);
        let frame = WireFrame::ok_response(json!(1), json!({ "blob": huge }));
        let mut buf = Vec::new();
        let err = write_frame(&mut buf, frame).await.unwrap_err();
        assert!(matches!(err, WireError::FrameTooLarge(_)));
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn read_frame_stalled_body_times_out_with_paused_clock() {
        tokio::time::pause();
        let (mut client, mut server) = tokio::io::duplex(64);
        let max_len = MAX_FRAME_BYTES as u32;
        client.write_all(&max_len.to_be_bytes()).await.unwrap();

        let err = read_frame_with_timeout(&mut server, Some(Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(matches!(err, WireError::ReadTimeout));
    }

    #[test]
    fn protocol_version_negotiation_handles_compatible_minors() {
        assert_eq!(
            negotiate_protocol_version("0.15", None, None).unwrap(),
            "0.15"
        );
        assert_eq!(
            negotiate_protocol_version("0.16", None, None).unwrap(),
            "0.16"
        );
        assert_eq!(
            negotiate_protocol_version("0.17", None, None).unwrap(),
            "0.17"
        );
        assert_eq!(
            negotiate_protocol_version("0.18", None, None).unwrap(),
            "0.18"
        );
        assert_eq!(
            negotiate_protocol_version("0.19", None, None).unwrap(),
            "0.19"
        );
        assert_eq!(
            negotiate_protocol_version("0.15", Some("0.1"), Some("0.20")).unwrap(),
            "0.19"
        );
        assert!(negotiate_protocol_version("0.14", None, None).is_err());
        assert!(negotiate_protocol_version("1.0", None, None).is_err());
        assert!(negotiate_protocol_version("0.20", None, None).is_err());
        assert!(negotiate_protocol_version("bad", None, None).is_err());
    }

    #[test]
    fn parse_instance_id_validation() {
        let id = parse_instance_id("tutor:user:1").unwrap();
        assert_eq!(id.template_id, "tutor");
        assert_eq!(id.key, "user:1");
        assert!(parse_instance_id("nocolon").is_err());
        assert!(parse_instance_id(":key").is_err());
        assert!(parse_instance_id("tpl:").is_err());
    }
}
