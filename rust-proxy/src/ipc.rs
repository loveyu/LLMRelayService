use crate::config::SyncConfigPayload;
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, mpsc};
use tracing::{error, info, warn};

const IPC_SOCKET_PATH: &str = "/tmp/lrs-ipc.sock";
const MAX_FRAME_LENGTH: usize = 16 * 1024 * 1024;
const IPC_QUEUE_CAPACITY: usize = 2048;

/// 兼容旧发送方：未显式指定来源时按真实转发处理。
fn default_source_request_type() -> String {
    "chat_completion".to_string()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TsToRustMessage {
    SyncConfig { payload: Box<SyncConfigPayload> },
    ReloadConfig,
    Ping { timestamp: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// 一次性 IPC 消息（发完即序列化丢弃，不会大量常驻），变体体积差异无实际性能影响。
#[allow(clippy::large_enum_variant)]
pub enum RustToTsMessage {
    RequestLog {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "createdAt")]
        created_at: u64,
        method: String,
        #[serde(rename = "routePrefix")]
        route_prefix: String,
        #[serde(rename = "upstreamType")]
        upstream_type: String,
        path: String,
        url: String,
        #[serde(rename = "targetUrl")]
        target_url: String,
        #[serde(rename = "requestModel")]
        request_model: String,
        #[serde(rename = "upstreamRequestModel", default)]
        upstream_request_model: Option<String>,
        #[serde(rename = "originalPayload")]
        original_payload: Option<String>,
        #[serde(rename = "forwardedPayload")]
        forwarded_payload: Option<String>,
        #[serde(rename = "originalHeaders")]
        original_headers: serde_json::Value,
        #[serde(rename = "forwardHeaders")]
        forward_headers: serde_json::Value,
        #[serde(rename = "apiKeyId")]
        api_key_id: Option<String>,
        #[serde(rename = "apiKeyName")]
        api_key_name: Option<String>,
        /// 请求来源类型：真实转发为 "chat_completion"，连通性测试为 "connectivity_test"。
        /// 控制台据此区分展示，并把测试请求排除出用量统计。
        #[serde(rename = "sourceRequestType", default = "default_source_request_type")]
        source_request_type: String,
        /// 故障转移信息（与 TS `index.ts` 转发路径语义一致）。当前请求为兜底路由时，
        /// `failover_from`/`original_route_prefix` 记录初始路由；`failover_chain` 为已失败路由列表。
        #[serde(rename = "failoverFrom", default)]
        failover_from: Option<String>,
        #[serde(rename = "failoverChain", default)]
        failover_chain: Vec<String>,
        #[serde(rename = "failoverReason", default)]
        failover_reason: Option<String>,
        /// 首次上游尝试的结果。默认 None，兼容旧 TS 日志接收端与连通性测试消息。
        #[serde(rename = "initialResponseStatus", default)]
        initial_response_status: Option<u16>,
        #[serde(rename = "initialResponseStatusText", default)]
        initial_response_status_text: Option<String>,
        #[serde(rename = "initialCompletedAt", default)]
        initial_completed_at: Option<u64>,
        #[serde(rename = "originalRoutePrefix", default)]
        original_route_prefix: Option<String>,
        #[serde(rename = "originalRequestModel", default)]
        original_request_model: Option<String>,
        #[serde(rename = "retryAttempt", default)]
        retry_attempt: u32,
    },
    ResponseLog {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "responseStatus")]
        response_status: u16,
        #[serde(rename = "responseStatusText")]
        response_status_text: String,
        #[serde(rename = "responseHeaders")]
        response_headers: serde_json::Value,
        #[serde(rename = "responseBodyBytes")]
        response_body_bytes: u64,
        #[serde(rename = "firstChunkAt")]
        first_chunk_at: Option<u64>,
        #[serde(rename = "firstTokenAt")]
        first_token_at: Option<u64>,
        #[serde(rename = "completedAt")]
        completed_at: Option<u64>,
        #[serde(rename = "hasStreamingContent")]
        has_streaming_content: bool,
        #[serde(rename = "responseModel")]
        response_model: Option<String>,
        #[serde(rename = "stopReason")]
        stop_reason: Option<String>,
        #[serde(rename = "inputTokens")]
        input_tokens: Option<u32>,
        #[serde(rename = "outputTokens")]
        output_tokens: Option<u32>,
        #[serde(rename = "totalTokens")]
        total_tokens: Option<u32>,
        #[serde(rename = "cacheCreationInputTokens")]
        cache_creation_input_tokens: Option<u32>,
        #[serde(rename = "cacheReadInputTokens")]
        cache_read_input_tokens: Option<u32>,
        #[serde(rename = "cachedInputTokens")]
        cached_input_tokens: Option<u32>,
        #[serde(rename = "responsePayload")]
        response_payload: Option<String>,
        /// 连接异常终止来源：`client` 表示下游客户端断开，`upstream` 表示上游连接中断。
        #[serde(rename = "disconnectSource", default)]
        disconnect_source: Option<String>,
        #[serde(rename = "disconnectedAt", default)]
        disconnected_at: Option<u64>,
    },
    /// 首次被自动故障转移吞掉的 429 快照；与最终 ResponseLog 分开，避免最终成功覆盖它。
    InitialRateLimitSnapshot {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "routePrefix")]
        route_prefix: String,
        #[serde(rename = "targetUrl")]
        target_url: String,
        #[serde(rename = "requestModel")]
        request_model: String,
        #[serde(rename = "forwardedPayload")]
        forwarded_payload: Option<String>,
        #[serde(rename = "forwardHeaders")]
        forward_headers: serde_json::Value,
        #[serde(rename = "responseHeaders")]
        response_headers: serde_json::Value,
        #[serde(rename = "responsePayload")]
        response_payload: Option<String>,
        #[serde(rename = "responsePayloadTruncated")]
        response_payload_truncated: bool,
    },
    RequestConfigSync,
    Pong {
        timestamp: u64,
    },
}

struct FrameCodec;

impl FrameCodec {
    fn decode(buf: &[u8]) -> Result<Option<(Vec<u8>, usize)>, String> {
        if buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if len > MAX_FRAME_LENGTH {
            return Err(format!("frame too large: {len} bytes"));
        }
        if buf.len() < 4 + len {
            return Ok(None);
        }
        Ok(Some((buf[4..4 + len].to_vec(), 4 + len)))
    }

    fn encode(payload: &[u8]) -> Result<Vec<u8>, String> {
        if payload.len() > MAX_FRAME_LENGTH {
            return Err(format!("outbound frame too large: {} bytes", payload.len()));
        }
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        Ok(frame)
    }
}

pub struct IpcSender {
    tx: mpsc::Sender<RustToTsMessage>,
}

impl IpcSender {
    pub fn send(&self, msg: RustToTsMessage) {
        if let Err(e) = self.tx.try_send(msg) {
            warn!("Failed to queue IPC message: {e}");
        }
    }

    #[cfg(test)]
    pub fn test_channel() -> (Self, mpsc::Receiver<RustToTsMessage>) {
        let (tx, rx) = mpsc::channel(256);
        (Self { tx }, rx)
    }
}

pub struct IpcShutdownHandle {
    socket_path: PathBuf,
    accept_handle: tokio::task::JoinHandle<()>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    forward_handle: tokio::task::JoinHandle<()>,
    writer_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl IpcShutdownHandle {
    /// Graceful cleanup: stop accepting new connections, drain queued IPC log frames up to 2s,
    /// then clean up socket file.
    pub async fn shutdown(self) {
        self.accept_handle.abort();
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let _ = self.forward_handle.await;
            let handles = {
                let mut guard = self.writer_handles.lock().await;
                std::mem::take(&mut *guard)
            };
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await;
        let _ = tokio::fs::remove_file(&self.socket_path).await;
    }
}

const IPC_CONTROL_QUEUE_CAPACITY: usize = 64;

pub struct IpcBridge {
    pub sender: IpcSender,
    pub config_rx: mpsc::Receiver<SyncConfigPayload>,
    pub shutdown_handle: IpcShutdownHandle,
}

impl IpcBridge {
    pub async fn start() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let socket_path =
            std::env::var("LRS_IPC_SOCKET").unwrap_or_else(|_| IPC_SOCKET_PATH.to_string());
        let path = PathBuf::from(&socket_path);

        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // 直接删除可能残留的旧 socket（避免先 exists() 再 remove 的 TOCTOU）
        let _ = tokio::fs::remove_file(&path).await;

        let listener = UnixListener::bind(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            {
                warn!("Failed to set 0600 permissions on IPC socket {socket_path}: {e}");
            }
        }
        info!("IPC listening on {socket_path}");

        let (global_tx, mut global_rx) = mpsc::channel::<RustToTsMessage>(IPC_QUEUE_CAPACITY);
        let (config_tx, config_rx) = mpsc::channel::<SyncConfigPayload>(64);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let active_writers: Arc<Mutex<Vec<mpsc::Sender<RustToTsMessage>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let writer_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> =
            Arc::new(Mutex::new(Vec::new()));

        // Accept TS connections — spawn reader/writer per connection.
        // Wrapped in catch_unwind to recover from panics in the accept loop.
        let accept_handle = tokio::spawn({
            let config_tx = config_tx.clone();
            let active_writers = active_writers.clone();
            let writer_handles = writer_handles.clone();
            async move {
                loop {
                    let result = std::panic::AssertUnwindSafe(async {
                        loop {
                            match listener.accept().await {
                                Ok((stream, _)) => {
                                    info!("TS IPC connected");
                                    let (reader, writer) = stream.into_split();
                                    let (log_tx, log_rx) =
                                        mpsc::channel::<RustToTsMessage>(IPC_QUEUE_CAPACITY);
                                    let (ctrl_tx, ctrl_rx) = mpsc::channel::<RustToTsMessage>(
                                        IPC_CONTROL_QUEUE_CAPACITY,
                                    );

                                    active_writers.lock().await.push(log_tx);

                                    let config_tx_conn = config_tx.clone();
                                    let writer_task =
                                        tokio::spawn(write_frames(writer, ctrl_rx, log_rx));
                                    let abort_handle = writer_task.abort_handle();
                                    {
                                        let mut handles = writer_handles.lock().await;
                                        handles.retain(|h| !h.is_finished());
                                        handles.push(writer_task);
                                    }
                                    tokio::spawn(async move {
                                        read_frames(reader, config_tx_conn, ctrl_tx).await;
                                        abort_handle.abort();
                                    });
                                }
                                Err(e) => {
                                    error!("IPC accept error: {e}");
                                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                                }
                            }
                        }
                    })
                    .catch_unwind()
                    .await;

                    match result {
                        Ok(()) => return,
                        Err(_panic) => {
                            error!("IPC accept loop panicked, restarting in 1s");
                            tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                        }
                    }
                }
            }
        });

        // Forward global messages → all active connections; drain pending messages on shutdown.
        let forward_handle = tokio::spawn({
            let active_writers = active_writers.clone();
            let mut shutdown_rx = shutdown_rx;
            async move {
                loop {
                    let msg = tokio::select! {
                        biased;
                        maybe = global_rx.recv() => match maybe {
                            Some(m) => m,
                            None => break,
                        },
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                while let Ok(pending) = global_rx.try_recv() {
                                    dispatch_to_writers(&active_writers, pending).await;
                                }
                                break;
                            }
                            continue;
                        }
                    };
                    dispatch_to_writers(&active_writers, msg).await;
                }
                // Drop all log_tx clones so connected writers observe channel close and flush.
                active_writers.lock().await.clear();
            }
        });

        Ok(IpcBridge {
            sender: IpcSender { tx: global_tx },
            config_rx,
            shutdown_handle: IpcShutdownHandle {
                socket_path: path,
                accept_handle,
                shutdown_tx,
                forward_handle,
                writer_handles,
            },
        })
    }
}

async fn dispatch_to_writers(
    active_writers: &Arc<Mutex<Vec<mpsc::Sender<RustToTsMessage>>>>,
    msg: RustToTsMessage,
) {
    let mut writers = active_writers.lock().await;
    writers.retain(|tx| !tx.is_closed());
    if writers.is_empty() {
        warn!("IPC message dropped: no active TS connections");
        return;
    }
    for tx in writers.iter() {
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(msg.clone()) {
            warn!("IPC writer queue full, dropping log frame");
        }
    }
}

async fn read_frames(
    mut reader: impl AsyncRead + Unpin,
    config_tx: mpsc::Sender<SyncConfigPayload>,
    control_tx: mpsc::Sender<RustToTsMessage>,
) {
    let mut buf = Vec::with_capacity(65536);
    let mut tmp = vec![0u8; 65536];

    loop {
        match reader.read(&mut tmp).await {
            Ok(0) => {
                info!("TS IPC disconnected");
                return;
            }
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                loop {
                    match FrameCodec::decode(&buf) {
                        Ok(Some((payload, consumed))) => {
                            buf.drain(..consumed);
                            match serde_json::from_slice::<TsToRustMessage>(&payload) {
                                Ok(msg) => match msg {
                                    TsToRustMessage::SyncConfig { payload } => {
                                        info!(
                                            "Config sync: {} providers, {} aliases, {} keys",
                                            payload.providers.len(),
                                            payload.aliases.len(),
                                            payload.api_keys.len(),
                                        );
                                        let _ = config_tx.send(*payload).await;
                                    }
                                    TsToRustMessage::ReloadConfig => {
                                        info!("TS requested config reload");
                                        let _ =
                                            control_tx.try_send(RustToTsMessage::RequestConfigSync);
                                    }
                                    TsToRustMessage::Ping { timestamp } => {
                                        let _ = control_tx
                                            .try_send(RustToTsMessage::Pong { timestamp });
                                    }
                                },
                                Err(e) => warn!("Bad IPC frame: {e}"),
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            // 帧头损坏或超限会破坏后续流边界，必须关闭连接让对端重连
                            warn!("Frame decode error, closing IPC connection: {e}");
                            return;
                        }
                    }
                }
            }
            Err(e) => {
                error!("IPC read error: {e}");
                return;
            }
        }
    }
}

async fn write_frames(
    mut writer: impl AsyncWrite + Unpin,
    mut ctrl_rx: mpsc::Receiver<RustToTsMessage>,
    mut log_rx: mpsc::Receiver<RustToTsMessage>,
) {
    loop {
        // 控制帧（Pong/RequestConfigSync）始终优先于日志帧，防止高负载日志背压饿死心跳
        let msg = tokio::select! {
            biased;
            maybe = ctrl_rx.recv() => match maybe {
                Some(m) => m,
                None => {
                    while let Ok(m) = log_rx.try_recv() {
                        if !write_single_frame(&mut writer, &m).await {
                            return;
                        }
                    }
                    return;
                }
            },
            maybe = log_rx.recv() => match maybe {
                Some(m) => m,
                None => return,
            },
        };
        if !write_single_frame(&mut writer, &msg).await {
            return;
        }
    }
}

async fn write_single_frame(writer: &mut (impl AsyncWrite + Unpin), msg: &RustToTsMessage) -> bool {
    match serde_json::to_vec(msg) {
        Ok(payload) => match FrameCodec::encode(&payload) {
            Ok(frame) => {
                if let Err(e) = writer.write_all(&frame).await {
                    error!("IPC write error: {e}");
                    return false;
                }
            }
            Err(e) => warn!("Skipping oversized IPC frame: {e}"),
        },
        Err(e) => warn!("Serialize error: {e}"),
    }
    true
}
