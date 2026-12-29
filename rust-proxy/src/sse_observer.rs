use bytes::Bytes;
use futures::Stream;
use serde_json::Value;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::Notify;
use tokio::time::Instant;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_DURATION_SECS: u64 = 300;
const MAX_INCREMENTAL_LINE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Default)]
pub struct SseUsage {
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub total_tokens: Option<u32>,
    pub cache_creation_input_tokens: Option<u32>,
    pub cache_read_input_tokens: Option<u32>,
    pub cached_input_tokens: Option<u32>,
    pub stop_reason: Option<String>,
}

/// 增量行级 SSE 解析状态机：不受日志 payload 4MB/300s 截断限制，持续提取 TTFT、usage 与 stop_reason。
#[derive(Default)]
struct IncrementalSseParser {
    line_buf: Vec<u8>,
    drop_until_newline: bool,
    current_event: String,
    usage: SseUsage,
    saw_first_token: bool,
}

impl IncrementalSseParser {
    fn feed(&mut self, chunk: &[u8]) -> bool {
        let prev_first = self.saw_first_token;
        for &b in chunk {
            if b == b'\n' {
                if self.drop_until_newline {
                    self.drop_until_newline = false;
                    self.line_buf.clear();
                    continue;
                }
                let line = std::mem::take(&mut self.line_buf);
                self.process_line(&line);
            } else if !self.drop_until_newline {
                if self.line_buf.len() >= MAX_INCREMENTAL_LINE_BYTES {
                    self.line_buf.clear();
                    self.drop_until_newline = true;
                } else {
                    self.line_buf.push(b);
                }
            }
        }
        !prev_first && self.saw_first_token
    }

    fn flush_tail(&mut self) {
        if !self.drop_until_newline && !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.process_line(&line);
        }
    }

    fn process_line(&mut self, raw: &[u8]) {
        let trimmed_bytes = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Ok(line) = std::str::from_utf8(trimmed_bytes) else {
            return;
        };
        if line.trim().is_empty() {
            self.current_event.clear();
            return;
        }
        if let Some(et) = line.strip_prefix("event:") {
            self.current_event = et.trim().to_string();
            return;
        }
        let Some(data_raw) = line.strip_prefix("data:") else {
            return;
        };
        let data = data_raw.trim_start();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if !self.saw_first_token && detect_first_sse_token_value(&v) {
            self.saw_first_token = true;
        }
        extract_event_usage(&v, &self.current_event, &mut self.usage);
    }
}

pub(crate) struct PassthroughObserver {
    buffer: Vec<u8>,
    parser: IncrementalSseParser,
    pub first_chunk_at_ms: Option<u64>,
    pub first_token_at_ms: Option<u64>,
    pub total_bytes: u64,
    pub disconnect_source: Option<&'static str>,
    pub disconnected_at_ms: Option<u64>,
    truncated: bool,
    created_at_ms: u64,
    start: Instant,
    deadline: Instant,
}

impl PassthroughObserver {
    pub fn new(created_at_ms: u64) -> Self {
        let start = Instant::now();
        Self {
            buffer: Vec::with_capacity(65_536),
            parser: IncrementalSseParser::default(),
            first_chunk_at_ms: None,
            first_token_at_ms: None,
            total_bytes: 0,
            disconnect_source: None,
            disconnected_at_ms: None,
            truncated: false,
            created_at_ms,
            start,
            deadline: start + std::time::Duration::from_secs(MAX_DURATION_SECS),
        }
    }

    pub fn observe_chunk(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);
        let now = self.start.elapsed().as_millis() as u64;
        if self.first_chunk_at_ms.is_none() {
            self.first_chunk_at_ms = self.created_at_ms.checked_add(now);
        }

        // 无论日志 payload 是否已达 4MB / 300s 截断上限，增量行解析始终持续至流结束，
        // 避免长流丢失末尾的计费 usage 与 stop_reason，同时避免跨 chunk 分片漏判 TTFT。
        if self.parser.feed(chunk) && self.first_token_at_ms.is_none() {
            self.first_token_at_ms = self.created_at_ms.checked_add(now);
        }

        if self.truncated {
            return;
        }
        if self.check_timeout() {
            self.truncated = true;
            return;
        }
        if self.buffer.len() + chunk.len() > MAX_BYTES {
            let remaining = MAX_BYTES.saturating_sub(self.buffer.len());
            if remaining > 0 {
                self.buffer.extend_from_slice(&chunk[..remaining]);
            }
            self.truncated = true;
        } else {
            self.buffer.extend_from_slice(chunk);
        }
    }

    pub fn check_timeout(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn mark_disconnect(&mut self, source: &'static str) {
        if self.disconnect_source.is_some() {
            return;
        }
        self.disconnect_source = Some(source);
        self.disconnected_at_ms =
            self.created_at_ms.checked_add(self.start.elapsed().as_millis() as u64);
    }

    /// 一次性提取最终 usage 与日志文本，避免重复对 4MB buffer 执行 UTF-8 转换。
    pub fn finish_and_extract(&mut self) -> (SseUsage, String) {
        self.parser.flush_tail();
        let body = String::from_utf8_lossy(&self.buffer).into_owned();
        let mut usage = self.parser.usage.clone();
        // Fallback: 部分上游即便响应 Content-Type: text/event-stream 也可能返回单个 JSON 错误体
        if usage.input_tokens.is_none()
            && usage.output_tokens.is_none()
            && let Ok(v) = serde_json::from_str::<Value>(&body)
        {
            extract_usage_values(&v, &mut usage);
            extract_gemini_usage(&v, &mut usage);
            if usage.stop_reason.is_none()
                && let Some(sr) = v.get("stop_reason").and_then(|v| v.as_str())
            {
                usage.stop_reason = Some(sr.to_string());
            }
        }
        (usage, body)
    }

    #[cfg(test)]
    pub fn parse_usage(&mut self) -> SseUsage {
        self.finish_and_extract().0
    }

    #[cfg(test)]
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.buffer).to_string()
    }
}

#[derive(Clone)]
pub struct SseObserverHandle {
    pub observer: Arc<Mutex<Option<PassthroughObserver>>>,
    pub notify: Arc<Notify>,
}

impl SseObserverHandle {
    pub fn new(created_at_ms: u64) -> Self {
        Self {
            observer: Arc::new(Mutex::new(Some(PassthroughObserver::new(created_at_ms)))),
            notify: Arc::new(Notify::new()),
        }
    }
}

pub struct ObservingSseStream<S> {
    inner: S,
    observer: Arc<Mutex<Option<PassthroughObserver>>>,
    notify: Arc<Notify>,
    finished: bool,
}

impl<S> ObservingSseStream<S> {
    pub fn new(inner: S, handle: SseObserverHandle) -> Self {
        Self { inner, observer: handle.observer, notify: handle.notify, finished: false }
    }
}

impl<S> Drop for ObservingSseStream<S> {
    fn drop(&mut self) {
        if !self.finished {
            let mut guard = self.observer.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut obs) = *guard {
                obs.mark_disconnect("client");
            }
        }
        self.notify.notify_one();
    }
}

impl<S, E> Stream for ObservingSseStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Debug,
{
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                let mut guard = self.observer.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut obs) = *guard {
                    obs.observe_chunk(&chunk);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => {
                {
                    let mut guard = self.observer.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref mut obs) = *guard {
                        obs.mark_disconnect("upstream");
                    }
                }
                self.finished = true;
                Poll::Ready(Some(Err(axum::Error::new(format!("{e:?}")))))
            }
            Poll::Ready(None) => {
                self.finished = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

fn detect_first_sse_token_value(v: &Value) -> bool {
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ty {
        "content_block_start" => {
            if let Some(block) = v.get("content_block")
                && matches!(
                    block.get("type").and_then(|t| t.as_str()),
                    Some("text") | Some("thinking")
                )
            {
                return true;
            }
        }
        "content_block_delta" => {
            if let Some(delta) = v.get("delta") {
                let dt = delta.get("type").and_then(|t| t.as_str());
                if dt == Some("text_delta")
                    && !delta.get("text").and_then(|t| t.as_str()).unwrap_or("").is_empty()
                {
                    return true;
                }
                if dt == Some("thinking_delta")
                    && !delta.get("thinking").and_then(|t| t.as_str()).unwrap_or("").is_empty()
                {
                    return true;
                }
            }
        }
        "message_start" => {
            if let Some(msg) = v.get("message")
                && msg.get("content").and_then(|c| c.as_array()).is_some_and(|arr| !arr.is_empty())
            {
                return true;
            }
        }
        "response.output_text.delta" | "response.reasoning_text.delta" | "output_text.delta" => {
            if v.get("delta").and_then(|d| d.as_str()).is_some_and(|t| !t.is_empty()) {
                return true;
            }
        }
        _ => {
            if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
                for c in choices {
                    let Some(delta) = c.get("delta") else {
                        continue;
                    };
                    let text_of = |k: &str| {
                        delta.get(k).and_then(|x| x.as_str()).is_some_and(|t| !t.is_empty())
                    };
                    if text_of("content") || text_of("reasoning_content") || text_of("reasoning") {
                        return true;
                    }
                }
            }
            // Gemini SSE: candidates[].content.parts[].text
            if let Some(candidates) = v.get("candidates").and_then(|c| c.as_array()) {
                for cand in candidates {
                    if let Some(parts) =
                        cand.get("content").and_then(|c| c.get("parts")).and_then(|p| p.as_array())
                        && parts.iter().any(|p| {
                            p.get("text").and_then(|t| t.as_str()).is_some_and(|s| !s.is_empty())
                        })
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
fn detect_first_sse_token(text: &str) -> bool {
    let mut parser = IncrementalSseParser::default();
    parser.feed(text.as_bytes());
    parser.flush_tail();
    parser.saw_first_token
}

#[cfg(test)]
pub fn parse_sse_usage(body: &str) -> SseUsage {
    let mut parser = IncrementalSseParser::default();
    parser.feed(body.as_bytes());
    parser.flush_tail();
    let mut usage = parser.usage;
    // Fallback: some upstreams answer with a single JSON body (e.g. an error
    // envelope) despite an event-stream content-type — parse it whole.
    if usage.input_tokens.is_none()
        && usage.output_tokens.is_none()
        && let Ok(v) = serde_json::from_str::<Value>(body)
    {
        extract_usage_values(&v, &mut usage);
        extract_gemini_usage(&v, &mut usage);
        if usage.stop_reason.is_none()
            && let Some(sr) = v.get("stop_reason").and_then(|v| v.as_str())
        {
            usage.stop_reason = Some(sr.to_string());
        }
    }
    usage
}

fn is_non_terminal_response_status(status: &str) -> bool {
    matches!(status, "in_progress" | "queued")
}

fn extract_event_usage(v: &Value, event_type: &str, usage: &mut SseUsage) {
    // Anthropic Messages: usage nests under `message` (message_start);
    // stop_reason rides on `delta.stop_reason` (message_delta).
    let effective_event = if !event_type.is_empty() {
        event_type
    } else {
        v.get("type").and_then(|t| t.as_str()).unwrap_or("")
    };
    match effective_event {
        "message_start" => {
            if let Some(msg) = v.get("message") {
                extract_usage_values(msg, usage);
            }
        }
        "message_delta" => {
            if let Some(delta) = v.get("delta")
                && let Some(sr) = delta.get("stop_reason").and_then(|x| x.as_str())
            {
                usage.stop_reason = Some(sr.to_string());
            }
        }
        _ => {}
    }
    // Provider-generic root `usage` (OpenAI Chat Completions final frame / Anthropic message_delta)
    extract_usage_values(v, usage);
    // Gemini `usageMetadata` & `candidates[].finishReason`
    extract_gemini_usage(v, usage);
    // OpenAI Responses API nests usage and status under `response`.
    if let Some(resp) = v.get("response") {
        extract_usage_values(resp, usage);
        if let Some(sr) = resp.get("status").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            let should_write = match usage.stop_reason.as_deref() {
                None => true,
                Some(prev) => {
                    is_non_terminal_response_status(prev) && !is_non_terminal_response_status(sr)
                }
            };
            if should_write {
                usage.stop_reason = Some(sr.to_string());
            }
        }
    }
    // OpenAI Chat Completions stop signal: choices[].finish_reason.
    if usage.stop_reason.is_none()
        && let Some(choices) = v.get("choices").and_then(|c| c.as_array())
    {
        for c in choices {
            if let Some(fr) =
                c.get("finish_reason").and_then(|x| x.as_str()).filter(|s| !s.is_empty())
            {
                usage.stop_reason = Some(fr.to_string());
                break;
            }
        }
    }
}

fn clamp_u32(val: u64) -> u32 {
    val.min(u32::MAX as u64) as u32
}

fn extract_gemini_usage(v: &Value, usage: &mut SseUsage) {
    if let Some(meta) = v.get("usageMetadata") {
        let update = |current: &mut Option<u32>, new: Option<u64>| {
            if let Some(n) = new.map(clamp_u32)
                && (!current.is_some_and(|c| c > 0) || n > 0)
            {
                *current = Some(n);
            }
        };
        update(&mut usage.input_tokens, meta.get("promptTokenCount").and_then(|x| x.as_u64()));
        update(&mut usage.output_tokens, meta.get("candidatesTokenCount").and_then(|x| x.as_u64()));
        update(&mut usage.total_tokens, meta.get("totalTokenCount").and_then(|x| x.as_u64()));
        update(
            &mut usage.cached_input_tokens,
            meta.get("cachedContentTokenCount").and_then(|x| x.as_u64()),
        );
    }
    if usage.stop_reason.is_none()
        && let Some(candidates) = v.get("candidates").and_then(|c| c.as_array())
    {
        for cand in candidates {
            if let Some(fr) =
                cand.get("finishReason").and_then(|x| x.as_str()).filter(|s| !s.is_empty())
            {
                usage.stop_reason = Some(fr.to_string());
                break;
            }
        }
    }
}

fn extract_usage_values(v: &Value, usage: &mut SseUsage) {
    if let Some(u) = v.get("usage") {
        let extract = |keys: &[&str]| -> Option<u32> {
            for k in keys {
                if let Some(val) = u.get(k).and_then(|v| v.as_u64()) {
                    return Some(clamp_u32(val));
                }
            }
            None
        };
        let update = |current: &mut Option<u32>, new: Option<u32>| {
            if let Some(n) = new
                && (!current.is_some_and(|c| c > 0) || n > 0)
            {
                *current = Some(n);
            }
        };
        update(&mut usage.input_tokens, extract(&["input_tokens", "prompt_tokens"]));
        update(&mut usage.output_tokens, extract(&["output_tokens", "completion_tokens"]));
        update(&mut usage.total_tokens, extract(&["total_tokens"]));
        update(&mut usage.cache_creation_input_tokens, extract(&["cache_creation_input_tokens"]));
        update(&mut usage.cache_read_input_tokens, extract(&["cache_read_input_tokens"]));
        update(&mut usage.cached_input_tokens, extract(&["cached_tokens"]));
        // 同时兼容 OpenAI Chat `prompt_tokens_details.cached_tokens` 与 Responses `input_tokens_details.cached_tokens`
        if usage.cached_input_tokens.is_none()
            && let Some(cached) = u
                .get("prompt_tokens_details")
                .or_else(|| u.get("input_tokens_details"))
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|v| v.as_u64())
        {
            usage.cached_input_tokens = Some(clamp_u32(cached));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn observing_stream_captures_full_openai_sse_body_and_usage() {
        // Drives the real ObservingSseStream (the wrapper now also used by the
        // model-rewrite / conversion SSE branches) over an OpenAI Chat Completions
        // stream and asserts the observer ends up with the full body, parsed usage,
        // and a first-token timestamp — the exact data Path B logs to the console.
        let handle = SseObserverHandle::new(1_000);
        let frames = [
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6}}\n\n",
            "data: [DONE]\n\n",
        ];
        let chunks: Vec<Result<Bytes, std::io::Error>> =
            frames.iter().map(|f| Ok(Bytes::copy_from_slice(f.as_bytes()))).collect();
        let mut stream = ObservingSseStream::new(futures::stream::iter(chunks), handle.clone());
        while stream.next().await.is_some() {}
        drop(stream);
        // Drop fires notify_one; Path B awaits this in production.
        handle.notify.notified().await;

        let mut guard = handle.observer.lock().unwrap();
        let obs = guard.as_mut().expect("observer retained");
        assert!(obs.body_text().contains("\"content\":\"pong\""));
        assert!(obs.body_text().contains("[DONE]"));
        // Role-only first chunk must not count as a token; the "pong" delta must.
        assert!(obs.first_token_at_ms.is_some());
        assert!(obs.first_chunk_at_ms.is_some());
        let usage = obs.parse_usage();
        assert_eq!(usage.input_tokens, Some(5));
        assert_eq!(usage.output_tokens, Some(1));
        assert_eq!(usage.total_tokens, Some(6));
        assert_eq!(usage.stop_reason.as_deref(), Some("stop"));
        assert_eq!(obs.disconnect_source, None);
        assert_eq!(obs.disconnected_at_ms, None);
    }

    #[tokio::test]
    async fn dropping_unfinished_stream_records_client_disconnect() {
        let handle = SseObserverHandle::new(1_000);
        let stream = ObservingSseStream::new(
            futures::stream::pending::<Result<Bytes, std::io::Error>>(),
            handle.clone(),
        );
        drop(stream);
        handle.notify.notified().await;

        let mut guard = handle.observer.lock().unwrap();
        let obs = guard.as_mut().expect("observer retained");
        assert_eq!(obs.disconnect_source, Some("client"));
        assert!(obs.disconnected_at_ms.is_some());
    }

    #[tokio::test]
    async fn upstream_stream_error_records_upstream_disconnect() {
        let handle = SseObserverHandle::new(1_000);
        let chunks =
            vec![Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "upstream closed"))];
        let mut stream = ObservingSseStream::new(futures::stream::iter(chunks), handle.clone());
        assert!(stream.next().await.expect("error item").is_err());
        drop(stream);
        handle.notify.notified().await;

        let mut guard = handle.observer.lock().unwrap();
        let obs = guard.as_mut().expect("observer retained");
        assert_eq!(obs.disconnect_source, Some("upstream"));
        assert!(obs.disconnected_at_ms.is_some());
    }

    #[test]
    fn parses_openai_chat_completions_sse_usage() {
        // Final frame of an OpenAI Chat Completions stream carries root-level usage
        // and finish_reason on the last choice.
        let body = "\
data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":7,\"total_tokens\":49,\"prompt_tokens_details\":{\"cached_tokens\":12}}}\n\
\n\
data: [DONE]\n\
\n";
        let usage = parse_sse_usage(body);
        assert_eq!(usage.input_tokens, Some(42));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.total_tokens, Some(49));
        assert_eq!(usage.cached_input_tokens, Some(12));
        assert_eq!(usage.stop_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn detects_openai_first_token_but_not_role_chunk() {
        assert!(!detect_first_sse_token(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n"
        ));
        assert!(detect_first_sse_token(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n"
        ));
        // Reasoning models (deepseek/glm) stream reasoning_content before content.
        assert!(detect_first_sse_token(
            "data: {\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\" The\"}}]}\n\n"
        ));
    }

    #[test]
    fn parses_anthropic_messages_sse_usage() {
        let body = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":23}}\n\
\n";
        let usage = parse_sse_usage(body);
        assert_eq!(usage.input_tokens, Some(100));
        // output_tokens: starts at 1 (message_start), overwritten by 23 (message_delta).
        assert_eq!(usage.output_tokens, Some(23));
        assert_eq!(usage.stop_reason.as_deref(), Some("end_turn"));
        // Anthropic first-token detection still works.
        assert!(detect_first_sse_token(
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"x\"}}\n\n"
        ));
    }

    #[test]
    fn parses_openai_responses_sse_usage() {
        // OpenAI Responses API: response.completed nests usage under response.usage.
        let body = "\
event: response.output_text.delta\n\
data: {\"type\":\"output_text.delta\",\"delta\":\"hi\"}\n\
\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":8,\"output_tokens\":4,\"total_tokens\":12}}}\n\
\n";
        let usage = parse_sse_usage(body);
        assert_eq!(usage.input_tokens, Some(8));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(usage.total_tokens, Some(12));
        assert_eq!(usage.stop_reason.as_deref(), Some("completed"));
        assert!(detect_first_sse_token(
            "event: response.output_text.delta\ndata: {\"type\":\"output_text.delta\",\"delta\":\"hi\"}\n\n"
        ));
    }

    #[test]
    fn empty_body_yields_no_usage() {
        let usage = parse_sse_usage("");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
        assert_eq!(usage.stop_reason, None);
    }

    #[test]
    fn responses_api_tracks_real_delta_terminal_status_and_input_cached_tokens() {
        let body = "\
event: response.created\r\n\
data:{\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\r\n\
\r\n\
event: response.output_text.delta\r\n\
data:{\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\r\n\
\r\n\
event: response.completed\r\n\
data:{\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"total_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":64}}}}\r\n\
\r\n";
        assert!(detect_first_sse_token(body));
        let usage = parse_sse_usage(body);
        assert_eq!(usage.stop_reason.as_deref(), Some("completed"));
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cached_input_tokens, Some(64));
    }

    #[test]
    fn incremental_observer_keeps_trailing_usage_after_4mb_truncation_and_parses_gemini() {
        let mut obs = PassthroughObserver::new(1_000);
        // 先喂超过 4MB 的填充事件触发日志 payload 截断
        let pad = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
            "a".repeat(64 * 1024)
        );
        for _ in 0..70 {
            obs.observe_chunk(pad.as_bytes());
        }
        assert!(obs.truncated);
        // 截断后才到达流尾 usage 与 stop_reason，仍必须被增量状态机提取
        obs.observe_chunk(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":999,\"completion_tokens\":88,\"total_tokens\":1087}}\n\n",
        );
        let (usage, _) = obs.finish_and_extract();
        assert_eq!(usage.input_tokens, Some(999));
        assert_eq!(usage.output_tokens, Some(88));
        assert_eq!(usage.stop_reason.as_deref(), Some("stop"));

        // Gemini SSE
        let gemini = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":11,\"candidatesTokenCount\":22,\"totalTokenCount\":33,\"cachedContentTokenCount\":5}}\n\n";
        assert!(detect_first_sse_token(gemini));
        let g_usage = parse_sse_usage(gemini);
        assert_eq!(g_usage.input_tokens, Some(11));
        assert_eq!(g_usage.output_tokens, Some(22));
        assert_eq!(g_usage.total_tokens, Some(33));
        assert_eq!(g_usage.cached_input_tokens, Some(5));
        assert_eq!(g_usage.stop_reason.as_deref(), Some("STOP"));
    }
}
