//! Codex 浏览器收尾兼容：在三种协议归一化后拆分标记，必要时只补取一次正文。
//!
//! 物理调用的计费、缓存和协议转换由原链路负责。本模块只维护一个客户端响应的
//! 消息生命周期；普通文本只检查首个前缀，不等待整段答案，工具调用永不在代理内执行。

use super::{
    forwarder::ActiveConnectionGuard,
    providers::codex_chat_history::CodexChatHistoryStore,
    response_processor::strip_entity_headers_for_rebuilt_body,
    sse::{append_utf8_safe, strip_sse_field, take_sse_block},
    types::ProxyStatus,
    ProxyError,
};
use axum::{body::Body, response::Response};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::sync::RwLock;

const MARKER: &str = "::browser-complete{title=\"";
const PREFIX_LIMIT: usize = 1024;
const NUDGE: &str = "The browser activity is complete and its completion marker has been delivered. Continue from the results already obtained and give the user your final answer now, including any blocker. Do not repeat the marker or redo completed work.";
static MARKER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"^\s*::browser-complete\{title="(?:[^"\\\r\n]|\\["\\])*"\}"#).unwrap()
});
type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// 只接受最近一次用户消息之后确有 CUA 返回的请求；工具声明或历史标记不算证据。
/// 环境变量设为 0 可关闭兼容层，不改配置数据库，也不改变官方透传策略。
pub(super) fn request_is_eligible(body: &Value) -> bool {
    if std::env::var("CC_SWITCH_CODEX_BROWSER_COMPLETION").as_deref() == Ok("0") {
        return false;
    }
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return false;
    };
    let mut browser_calls = Vec::new();
    for item in items.iter().rev() {
        if item.get("role").and_then(Value::as_str) == Some("user") {
            break;
        }
        if item["type"] == "function_call_output" {
            if let Some(id) = item["call_id"].as_str() {
                browser_calls.push(id);
            }
        }
        if item["type"] == "function_call"
            && browser_calls.contains(&item["call_id"].as_str().unwrap_or(""))
            && (item["name"] == "mcp__cua_repl__js"
                || (item["namespace"] == "mcp__cua_repl" && item["name"] == "js"))
        {
            return true;
        }
    }
    false
}

/// 在原历史末尾回放本次完整输出，再追加 user 提示；不改稳定的 system/tools 前缀。
/// 保留原 previous_response_id 与输入，不能依赖 store:false 的本次响应可被上游查回。
/// 最后一条明确为 user，避免 Chat/Anthropic 把标记 assistant 当预填或直接拒绝。
pub(super) fn continuation_request(mut original: Value, previous: &Value) -> Value {
    let mut input = original["input"].as_array().cloned().unwrap_or_default();
    if let Some(output) = previous["output"].as_array() {
        input.extend(output.iter().cloned());
    }
    input.push(json!({"role":"user", "content":[{"type":"input_text","text":NUDGE}]}));
    original["input"] = input.into();
    original
}

/// 返回完整标记的字节长度；长度限制只约束控制前缀，不限制正常答案长度。
fn marker_len(text: &str) -> Option<usize> {
    MARKER_RE
        .find(text)
        .map(|m| m.end())
        .filter(|n| *n <= PREFIX_LIMIT)
}

/// 从消息中取可显示文本；reasoning 不参加“是否已有正文”的判断。
fn message_text(item: &Value) -> String {
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str().or_else(|| part["refusal"].as_str()))
        .collect()
}

/// 拆分一条以标记开头的消息，保留答案其它字段和引用信息，生成稳定的答案 ID。
fn split_message(item: &Value) -> Option<Vec<Value>> {
    if item["type"] != "message" || item["role"] != "assistant" {
        return None;
    }
    let text = message_text(item);
    let end = marker_len(&text)?;
    let mut marker = item.clone();
    marker["phase"] = "commentary".into();
    marker["content"] = json!([{"type":"output_text","text":&text[..end],"annotations":[]}]);
    let mut result = vec![marker];
    let answer_text = text[end..].trim_start();
    if !answer_text.is_empty() {
        let mut answer = item.clone();
        answer["id"] = format!("{}_answer", item["id"].as_str().unwrap_or("msg_browser")).into();
        answer["phase"] = "final_answer".into();
        let mut remaining = text.len() - answer_text.len();
        if let Some(parts) = answer["content"].as_array_mut() {
            for part in parts.iter_mut() {
                if let Some(text) = part["text"].as_str() {
                    let removed = remaining.min(text.len());
                    let chars = text[..removed].chars().count() as u64;
                    part["text"] = text[removed..].into();
                    remaining -= removed;
                    if let Some(annotations) = part["annotations"].as_array_mut() {
                        for annotation in annotations {
                            for key in ["start_index", "end_index"] {
                                if let Some(n) = annotation[key].as_u64() {
                                    annotation[key] = n.saturating_sub(chars).into();
                                }
                            }
                        }
                    }
                }
            }
            parts.retain(|part| part["text"].as_str() != Some(""));
        }
        result.push(answer);
    }
    Some(result)
}

/// 统一 JSON 与 SSE 终态快照的消息形状；返回是否命中标记、是否已有正文和工具调用。
fn normalize(response: &mut Value) -> (bool, bool, bool) {
    let mut matched = false;
    let mut answer = false;
    let mut call = false;
    if let Some(output) = response["output"].as_array_mut() {
        let mut normalized = Vec::new();
        for item in std::mem::take(output) {
            call |= item["type"].as_str().is_some_and(|t| t.ends_with("_call"));
            if let Some(parts) = split_message(&item) {
                matched = true;
                answer |= parts.len() > 1;
                normalized.extend(parts);
            } else {
                answer |= item["type"] == "message" && !message_text(&item).trim().is_empty();
                normalized.push(item);
            }
        }
        *output = normalized;
    }
    // 部分原生服务还提供便捷字段，必须和 output 的拆分结果一致。
    if response.get("output_text").is_some() {
        response["output_text"] = response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["phase"] != "commentary")
            .map(message_text)
            .collect::<String>()
            .into();
    }
    (matched, answer, call)
}

/// 收尾失败必须暴露为失败终态，不能把空答案当作成功；已发生的物理 usage 仍由原链路保存。
fn failure(message: &str) -> Value {
    json!({"type":"server_error","code":"terminal_continuation_failed","message":message})
}

/// 只观察浏览器逻辑响应的结果；物理请求的计费、熔断及总请求计数仍由旧链路维护。
/// 每个守卫独占此状态，失败最多修正一次；Chat 的最终工具历史迁移到客户端可见 ID。
pub(super) struct CompletionObserver {
    status: Arc<RwLock<ProxyStatus>>,
    chat_history: Option<Arc<CodexChatHistoryStore>>,
    failed: bool,
}

impl CompletionObserver {
    /// 首轮转发已记为成功后才创建，不能用于尚未完成选路或转发的请求。
    pub(super) fn new(
        status: Arc<RwLock<ProxyStatus>>,
        chat_history: Option<Arc<CodexChatHistoryStore>>,
    ) -> Self {
        Self {
            status,
            chat_history,
            failed: false,
        }
    }

    /// 将已计成功的逻辑请求修正为失败，不增加总数，也不修改供应商健康状态。
    async fn fail(&mut self, error: &Value) {
        if self.failed {
            return;
        }
        self.failed = true;
        let mut status = self.status.write().await;
        status.success_requests = status.success_requests.saturating_sub(1);
        status.failed_requests += 1;
        if status.total_requests > 0 {
            status.success_rate =
                status.success_requests as f32 / status.total_requests as f32 * 100.0;
        }
        status.last_error = Some(
            error["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| error.to_string()),
        );
    }

    /// 最终快照确定后更新面板，并将 Chat 历史原子迁至客户端 ID；物理计费仍保留 R2。
    async fn finish(&mut self, response: &Value, physical_id: &Value) {
        if matches!(response["status"].as_str(), Some("failed" | "incomplete"))
            || response["error"].is_object()
        {
            let error = response
                .get("error")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| failure("Browser response did not complete"));
            self.fail(&error).await;
        }
        if let Some(history) = &self.chat_history {
            history
                .record_response_for_client(physical_id.as_str().unwrap_or(""), response)
                .await;
        }
    }
}

/// 与原生 handler 保持同一判定：stream:true 且没有显式 JSON 类型时按 SSE 消费。
/// 只检查响应头，不预读正文，因此缺 Content-Type 的正常流仍能实时交付。
fn is_sse(response: &Response, requested_stream: bool) -> bool {
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let json = media_type == "application/json" || media_type.ends_with("+json");
    content_type.contains("text/event-stream") || (requested_stream && !json)
}

/// 沿用原生 SSE 聚合器的处理方式，以已完成输出项补齐稀疏终态。
/// 按上游 output_index 恢复顺序，缺失或空数组时补全，不覆盖已有非空快照。
fn restore_output(response: &mut Value, completed_items: &BTreeMap<u64, Value>) {
    let empty_or_missing = response["output"].as_array().is_none_or(Vec::is_empty);
    if empty_or_missing && !completed_items.is_empty() {
        response["output"] = completed_items.values().cloned().collect::<Vec<_>>().into();
    }
}

/// 判断 Responses 终态对象是否处于正常完成状态。
///
/// 兼容精简 `response.completed` 省略 `status` 的场景（仅当 `status` 显式存在
/// 且不为 `"completed"`，或携带非空 `error` 时才视为异常终态），与 Codex 客户端保持一致。
fn is_normal_completed_status(response: &Value) -> bool {
    let has_error = response.get("error").is_some_and(|v| !v.is_null());
    !has_error
        && response
            .get("status")
            .and_then(Value::as_str)
            .is_none_or(|status| status == "completed")
}

/// 读取归一化的非流响应；上游强制 SSE 时只接受明确的 terminal，不把断流当完成。
async fn read_response(response: Response) -> Result<Value, ProxyError> {
    let bytes = axum::body::to_bytes(
        response.into_body(),
        super::hyper_client::MAX_RESPONSE_BODY_BYTES,
    )
    .await
    .map_err(|e| ProxyError::ForwardFailed(e.to_string()))?;
    if let Ok(value) = serde_json::from_slice(&bytes) {
        return Ok(value);
    }
    let wire = String::from_utf8_lossy(&bytes);
    let mut completed_items = BTreeMap::new();
    for block in wire.replace("\r\n", "\n").split("\n\n") {
        if let Some(value) = parse_event(block) {
            if value["type"] == "response.output_item.done" {
                if let Some(index) = value["output_index"].as_u64() {
                    completed_items.insert(index, value["item"].clone());
                }
            }
            if matches!(
                value["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            ) {
                let mut response = value["response"].clone();
                restore_output(&mut response, &completed_items);
                return Ok(response);
            }
        }
    }
    Err(ProxyError::TransformError(
        "浏览器收尾响应缺少有效终态".into(),
    ))
}

/// 在统一出口执行拆分和至多一次续调。连接 guard 覆盖两次调用，客户端取消即释放。
/// 非流式沿用原请求总截止时间；流式补取响应头也受同一静默期约束，不重启重试预算。
pub(super) async fn guard_response<F, Fut>(
    response: Response,
    requested_stream: bool,
    connection_guard: Option<ActiveConnectionGuard>,
    deadline: Option<tokio::time::Instant>,
    idle_timeout: u64,
    mut observer: CompletionObserver,
    continuation: F,
) -> Result<Response, ProxyError>
where
    F: FnOnce(Value) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Response, ProxyError>> + Send + 'static,
{
    if !response.status().is_success() {
        return Ok(response);
    }
    if requested_stream && is_sse(&response, requested_stream) {
        let (mut parts, body) = response.into_parts();
        strip_entity_headers_for_rebuilt_body(&mut parts.headers);
        parts
            .headers
            .insert("content-type", "text/event-stream".parse().unwrap());
        let stream = guard_stream(body, connection_guard, idle_timeout, observer, continuation);
        return Ok(Response::from_parts(parts, Body::from_stream(stream)));
    }
    let work = async {
        let _guard = connection_guard;
        let (mut parts, body) = response.into_parts();
        let mut value = read_response(Response::from_parts(parts.clone(), body)).await?;
        let mut physical_id = value["id"].clone();
        let original = value.clone();
        let (matched, answer, call) = normalize(&mut value);
        if matched && !answer && !call && is_normal_completed_status(&value) {
            let next = continuation(original).await?;
            if !next.status().is_success() {
                let (mut parts, body) = next.into_parts();
                let value = read_response(Response::from_parts(parts.clone(), body)).await?;
                let error = value
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| failure("Browser continuation HTTP error"));
                observer.fail(&error).await;
                strip_entity_headers_for_rebuilt_body(&mut parts.headers);
                return Ok(Response::from_parts(parts, Body::from(value.to_string())));
            }
            let mut next = read_response(next).await?;
            physical_id = next["id"].clone();
            let (_, answer, call) = normalize(&mut next);
            mark_final_messages(&mut next);
            if !answer && !call && is_normal_completed_status(&next) {
                parts.status = axum::http::StatusCode::BAD_GATEWAY;
                value =
                    json!({"error":failure("Provider ended the browser turn without an answer")});
            } else {
                merge_output(&value, &mut next);
                value = next;
            }
        }
        observer.finish(&value, &physical_id).await;
        strip_entity_headers_for_rebuilt_body(&mut parts.headers);
        parts
            .headers
            .insert("content-type", "application/json".parse().unwrap());
        Ok(Response::from_parts(parts, Body::from(value.to_string())))
    };
    let result = match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, work)
            .await
            .unwrap_or_else(|_| Err(ProxyError::Timeout("浏览器收尾超过原请求总超时".into()))),
        None => work.await,
    };
    if let Err(error) = &result {
        observer.fail(&failure(&error.to_string())).await;
    }
    result
}

/// 合并客户端可见输出，保留第一轮收尾消息；usage 只保留最后一轮上下文语义。
/// 两轮物理费用在原 handler 内分别入账，不能在这里叠加 input 导致上下文虚增。
fn merge_output(first: &Value, next: &mut Value) {
    let mut output = first["output"].as_array().cloned().unwrap_or_default();
    if let Some(items) = next["output"].as_array() {
        output.extend(
            items
                .iter()
                .filter(|item| {
                    item["phase"] != "commentary" || marker_len(&message_text(item)).is_none()
                })
                .cloned(),
        );
    }
    next["output"] = output.into();
    next["id"] = first["id"].clone();
}

/// 桥接器没有 phase 字段时，补取的普通消息明确作为最终答复；已有 phase 不覆盖。
fn mark_final_messages(response: &mut Value) {
    if let Some(items) = response["output"].as_array_mut() {
        for item in items {
            if item["type"] == "message" && item.get("phase").is_none() {
                item["phase"] = "final_answer".into();
            }
        }
    }
}

/// 解码一个 SSE 块；复用公共分帧器，不能以 TCP chunk 边界代替事件边界。
fn parse_event(block: &str) -> Option<Value> {
    let data = block
        .lines()
        .filter_map(|line| strip_sse_field(line, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&data).ok()
}

/// 生成标准事件；所有候选流统一连续编号，新增/拆分事件后不会重复或倒退。
fn encode(mut event: Value, sequence: &mut u64) -> Bytes {
    event["sequence_number"] = (*sequence).into();
    *sequence += 1;
    Bytes::from(format!(
        "event: {}\ndata: {}\n\n",
        event["type"].as_str().unwrap_or("error"),
        event
    ))
}

/// 为拆分出来的消息维护完整生命周期；标记与正文必须有不同的 item ID。
fn message_events(item: &Value, index: u64) -> Vec<Value> {
    let mut added = item.clone();
    added["status"] = "in_progress".into();
    added["content"] = json!([]);
    let text = message_text(item);
    vec![
        json!({"type":"response.output_item.added","output_index":index,"item":added}),
        json!({"type":"response.content_part.added","output_index":index,"item_id":item["id"],"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","output_index":index,"item_id":item["id"],"content_index":0,"delta":text}),
        json!({"type":"response.output_text.done","output_index":index,"item_id":item["id"],"content_index":0,"text":text}),
        json!({"type":"response.content_part.done","output_index":index,"item_id":item["id"],"content_index":0,"part":item["content"][0]}),
        json!({"type":"response.output_item.done","output_index":index,"item":item}),
    ]
}

/// 快照中的工具只有明确完成后才能补 done。成功终态允许工具省略 status；失败或截断
/// 时缺少 status 不代表完成，显式 in_progress/incomplete/failed 在任何终态都不能提升。
/// 已由上游交付的生命周期保持原样，非工具输出不受此新增补发条件影响。
fn snapshot_item_can_finish(item: &Value, completed: bool) -> bool {
    if !item["type"]
        .as_str()
        .is_some_and(|typ| typ.ends_with("_call"))
    {
        return true;
    }
    match item.get("status").and_then(Value::as_str) {
        Some("completed") => true,
        None => completed,
        _ => false,
    }
}

/// 一条消息的暂存状态，只保存待识别前缀及首段正文。
/// 后续正文直接前传，done 快照沿用上游完整 item，不在守卫内缓存整段答案。
#[derive(Default)]
struct PendingMessage {
    events: Vec<Value>,
    text: String,
    marker: Option<Value>,
    answer_started: bool,
    // 只记录已交付正文的摘要，核对 done 是否修订/丢失正文，不复制整段长答案。
    answer_digest: Sha256,
}

impl PendingMessage {
    /// 正文已经向客户端发出后，done 必须恢复相同内容；不一致只能失败，不能静默改写。
    fn validate_answer(&self, answer: Option<Value>) -> Result<Value, Value> {
        let answer =
            answer.ok_or_else(|| failure("Browser answer is missing from the final item"))?;
        if Sha256::digest(message_text(&answer).as_bytes()) != self.answer_digest.clone().finalize()
        {
            return Err(failure("Browser answer changed in the final item"));
        }
        Ok(answer)
    }
}

/// 跨两轮保持响应 ID、输出索引和终态一致；每轮原始 usage 不在此合并。
#[derive(Default)]
struct Projection {
    id: Option<Value>,
    next_index: u64,
    indices: HashMap<String, u64>,
    source_indices: HashMap<u64, u64>,
    // 保存当前物理轮的原始 done，既用于稀疏终态，也用于续调的原始历史。
    completed_items: BTreeMap<u64, Value>,
    delivered_done: HashSet<String>,
    pending: HashMap<u64, PendingMessage>,
    saw_tool: bool,
    second: bool,
}

impl Projection {
    /// 为输出项分配跨轮唯一索引，第二轮不能从零重新开始。
    fn index(&mut self, id: &str) -> u64 {
        *self.indices.entry(id.to_string()).or_insert_with(|| {
            let n = self.next_index;
            self.next_index += 1;
            n
        })
    }

    /// 只重映射索引和顶层响应 ID，不触碰工具参数、reasoning 密文或引用内容。
    fn remap(&mut self, mut event: Value) -> Value {
        if self.second && event["item"]["type"] == "message" && event["item"].get("phase").is_none()
        {
            event["item"]["phase"] = "final_answer".into();
        }
        if let Some(index) = event["output_index"].as_u64() {
            if let Some(id) = event["item"]["id"].as_str() {
                let mapped = self.index(id);
                self.source_indices.insert(index, mapped);
            }
            if let Some(mapped) = self.source_indices.get(&index) {
                event["output_index"] = (*mapped).into();
            }
        }
        if let Some(id) = event["response"]["id"].as_str() {
            let logical_id = self.id.get_or_insert_with(|| id.into()).clone();
            event["response"]["id"] = logical_id;
        }
        if event["type"] == "response.output_item.done" {
            if let Some(id) = event["item"]["id"].as_str() {
                self.delivered_done.insert(id.to_owned());
            }
        }
        event
    }

    /// 前缀识别只暂扣当前 message 的生命周期；reasoning、工具和无关事件直接前传。
    fn event(&mut self, event: Value) -> Result<Vec<Value>, Value> {
        let kind = event["type"].as_str().unwrap_or("").to_string();
        self.saw_tool |= kind.contains("_call");
        if kind == "response.output_item.done" {
            if let Some(index) = event["output_index"].as_u64() {
                self.completed_items.insert(index, event["item"].clone());
            }
            self.saw_tool |= event["item"]["type"]
                .as_str()
                .is_some_and(|t| t.ends_with("_call"));
        }
        if self.second && matches!(kind.as_str(), "response.created" | "response.in_progress") {
            return Ok(vec![]);
        }
        if kind == "response.output_item.added" {
            let typ = event["item"]["type"].as_str().unwrap_or("");
            self.saw_tool |= typ.ends_with("_call");
            if typ == "message" {
                let index = event["output_index"].as_u64().unwrap_or(0);
                self.pending.insert(index, PendingMessage::default());
            }
        }
        let Some(source) = event["output_index"].as_u64() else {
            return Ok(vec![self.remap(event)]);
        };
        let Some(mut pending) = self.pending.remove(&source) else {
            return Ok(vec![self.remap(event)]);
        };
        let mut out = Vec::new();
        if kind == "response.output_text.delta" && !pending.answer_started {
            pending.text.push_str(event["delta"].as_str().unwrap_or(""));
        }
        if pending.marker.is_none() {
            pending.events.push(event.clone());
            if let Some(end) = marker_len(&pending.text) {
                let id = pending
                    .events
                    .first()
                    .and_then(|event| event["item"]["id"].as_str())
                    .unwrap_or("msg_browser");
                let marker = json!({"id":id,"type":"message","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":&pending.text[..end],"annotations":[]}]});
                if !self.second {
                    let index = self.index(id);
                    self.source_indices.insert(source, index);
                    out.extend(message_events(&marker, index));
                }
                pending.text = pending.text[end..].trim_start().to_string();
                pending.marker = Some(marker);
                pending.events.clear();
            } else {
                let text = pending.text.trim_start();
                let possible =
                    text.is_empty() || MARKER.starts_with(text) || text.starts_with(MARKER);
                if !possible
                    || pending.text.len() >= PREFIX_LIMIT
                    || kind == "response.output_item.done"
                {
                    return Ok(pending
                        .events
                        .into_iter()
                        .map(|event| self.remap(event))
                        .collect());
                }
                self.pending.insert(source, pending);
                return Ok(out);
            }
        }
        let marker = pending
            .marker
            .as_ref()
            .ok_or_else(|| failure("Browser completion marker is missing"))?;
        let id = format!("{}_answer", marker["id"].as_str().unwrap_or("msg_browser"));
        let index = if pending.answer_started || !pending.text.trim().is_empty() {
            self.index(&id)
        } else {
            self.next_index
        };
        // 前缀可能恰好止于一个 delta；只在第一段非空正文到达时创建答案消息。
        if !pending.answer_started {
            pending.text = pending.text.trim_start().to_string();
        }
        if !pending.text.is_empty() && !pending.answer_started {
            let item = json!({"id":id,"type":"message","role":"assistant","status":"in_progress","phase":"final_answer","content":[]});
            out.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
            out.push(json!({"type":"response.content_part.added","output_index":index,"item_id":id,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
            pending.answer_digest.update(pending.text.as_bytes());
            out.push(json!({"type":"response.output_text.delta","output_index":index,"item_id":id,"content_index":0,"delta":std::mem::take(&mut pending.text)}));
            pending.answer_started = true;
        } else if pending.answer_started && kind == "response.output_text.delta" {
            pending
                .answer_digest
                .update(event["delta"].as_str().unwrap_or("").as_bytes());
            out.push(json!({"type":"response.output_text.delta","output_index":index,"item_id":id,"content_index":0,"delta":event["delta"]}));
        }
        if kind == "response.output_item.done" {
            if pending.answer_started {
                let answer = pending.validate_answer(
                    split_message(&event["item"]).and_then(|parts| parts.into_iter().nth(1)),
                )?;
                out.extend(message_events(&answer, index).into_iter().skip(3));
            }
        } else {
            self.pending.insert(source, pending);
        }
        Ok(out)
    }

    /// 终态快照按实际分配索引排序，已延迟的空消息在此刷出，不能留下悬空 added。
    fn terminal(&mut self, response: &mut Value, completed: bool) -> Result<Vec<Value>, Value> {
        let pending = std::mem::take(&mut self.pending);
        let mut out = Vec::new();
        if self.id.is_none() {
            self.id = Some(response["id"].clone());
            out.push(json!({"type":"response.created","response":{"id":response["id"],"status":"in_progress","output":[]}}));
        }
        for (_, pending) in pending {
            if pending.answer_started {
                let marker = pending
                    .marker
                    .as_ref()
                    .ok_or_else(|| failure("Browser completion marker is missing"))?;
                let id = format!("{}_answer", marker["id"].as_str().unwrap_or("msg_browser"));
                let answer = pending.validate_answer(
                    response["output"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|item| item["id"] == id)
                        .cloned(),
                )?;
                let index = self.index(&id);
                out.extend(message_events(&answer, index).into_iter().skip(3));
            }
            out.extend(pending.events.into_iter().map(|event| self.remap(event)));
        }
        if let Some(items) = response["output"].as_array_mut() {
            if self.second {
                items.retain(|item| {
                    item["phase"] != "commentary" || marker_len(&message_text(item)).is_none()
                });
            }
            for item in items.iter() {
                let id = item["id"].as_str().unwrap_or("");
                let unseen = !self.indices.contains_key(id);
                // 即使未完成项不补发生命周期事件，也要先占位分配索引，
                // 避免后续 sort_by_key 回落到 0 把它排到已交付消息前面。
                let index = self.index(id);
                if !snapshot_item_can_finish(item, completed) {
                    continue;
                }
                if item["type"] == "message" {
                    // 原生 Responses 可能直接给完整快照；此时仍须向客户端交付收尾消息。
                    if unseen {
                        out.extend(message_events(item, index));
                    }
                } else if !self.delivered_done.contains(id) {
                    // 工具可能只在终态快照出现；客户端依靠 done 执行，不能只写入 output。
                    if unseen {
                        out.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
                    }
                    out.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
                    self.delivered_done.insert(id.to_owned());
                }
            }
            items.sort_by_key(|item| {
                self.indices
                    .get(item["id"].as_str().unwrap_or(""))
                    .copied()
                    .unwrap_or(0)
            });
        }
        if let Some(id) = &self.id {
            response["id"] = id.clone();
        }
        Ok(out)
    }
}

/// 将续调意外返回的 JSON 变成同一事件输入；不要求上游一定服从 stream:true。
async fn response_stream(response: Response) -> Result<ByteStream, Value> {
    if response.status().is_success() && is_sse(&response, true) {
        return Ok(Box::pin(
            response
                .into_body()
                .into_data_stream()
                .map(|v| v.map_err(std::io::Error::other)),
        ));
    }
    let status = response.status();
    let value = read_response(response)
        .await
        .map_err(|error| failure(&error.to_string()))?;
    if !status.is_success() {
        // handler 已按 Codex 契约规整错误。保持 code/type/param 等字段原样，
        // 否则客户端会把上下文超限等终止错误误判成可重试的 server_error。
        return Err(value
            .get("error")
            .filter(|error| error.is_object())
            .cloned()
            .unwrap_or_else(|| failure(&format!("Browser continuation HTTP {status}"))));
    }
    let mut events = vec![
        json!({"type":"response.created","response":{"id":value["id"],"status":"in_progress"}}),
    ];
    if let Some(items) = value["output"].as_array() {
        for (i, item) in items.iter().enumerate() {
            if item["type"] == "message" {
                events.extend(message_events(item, i as u64));
            } else if snapshot_item_can_finish(item, value["status"] == "completed") {
                events.push(
                    json!({"type":"response.output_item.added","output_index":i,"item":item}),
                );
                events
                    .push(json!({"type":"response.output_item.done","output_index":i,"item":item}));
            }
        }
    }
    let kind = match value["status"].as_str() {
        Some("failed") => "response.failed",
        Some("incomplete") => "response.incomplete",
        _ => "response.completed",
    };
    events.push(json!({"type":kind,"response":value}));
    let mut sequence = 0;
    Ok(Box::pin(futures::stream::iter(
        events
            .into_iter()
            .map(move |v| Ok(encode(v, &mut sequence))),
    )))
}

/// 惰性驱动两轮流，扣住首轮 completed；只在正常 stop、仅标记且无工具时补取。
/// drop 此流会取消在途读取/续调并释放连接；错误和不完整终态不会触发第三次发送。
fn guard_stream<F, Fut>(
    body: Body,
    guard: Option<ActiveConnectionGuard>,
    idle: u64,
    mut observer: CompletionObserver,
    continuation: F,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    F: FnOnce(Value) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Response, ProxyError>> + Send + 'static,
{
    async_stream::stream! {
        let _guard = guard;
        let mut source: ByteStream = Box::pin(body.into_data_stream().map(|v| v.map_err(std::io::Error::other)));
        let mut continuation = Some(continuation);
        let mut projection = Projection::default();
        let mut sequence = 0;
        let mut first = None;
        'legs: loop {
            let mut buffer = String::new();
            let mut remainder = Vec::new();
            loop {
                let chunk = if idle > 0 {
                    match tokio::time::timeout(Duration::from_secs(idle), source.next()).await {
                        Ok(chunk) => chunk,
                        Err(_) => Some(Err(std::io::Error::other("浏览器收尾流静默期超时"))),
                    }
                } else { source.next().await };
                match chunk {
                    Some(Ok(bytes)) => append_utf8_safe(&mut buffer, &mut remainder, &bytes),
                    Some(Err(error)) => {
                        let error = failure(&error.to_string());
                        observer.fail(&error).await;
                        yield Ok(encode(json!({"type":"response.failed","response":{"id":projection.id,"status":"failed","error":error}}), &mut sequence));
                        return;
                    }
                    None => {
                        // 合法的最后一个事件可以没有空行；没有终态则明确失败。
                        if buffer.trim().is_empty() {
                            let error = failure("Upstream ended without a terminal event");
                            observer.fail(&error).await;
                            yield Ok(encode(json!({"type":"response.failed","response":{"id":projection.id,"status":"failed","error":error}}), &mut sequence));
                            return;
                        }
                        buffer.push_str("\n\n");
                    }
                }
                while let Some(block) = take_sse_block(&mut buffer) {
                    let Some(mut event) = parse_event(&block) else {
                        // 保留上游注释/保活，不能让前缀检测制造客户端静默超时。
                        // [DONE] 是物理流边界，逻辑响应只由下面的 Responses 终态结束。
                        if !block.lines().any(|line| strip_sse_field(line, "data").is_some_and(|data| data.trim() == "[DONE]")) {
                            yield Ok(Bytes::from(format!("{block}\n\n")));
                        }
                        continue;
                    };
                    let kind = event["type"].as_str().unwrap_or("").to_string();
                    if matches!(kind.as_str(), "response.completed" | "response.incomplete" | "response.failed") {
                        // 业务终态就是本轮边界，不等待 EOF 或终态后的保活。
                        // 立即释放物理流，由原 SseUsageFinishGuard::Drop 收尾已收到的 usage；
                        // 不启动后台 drain，客户端取消仍能释放全部连接与在途续调。
                        drop(source);
                        restore_output(&mut event["response"], &projection.completed_items);
                        let original = event["response"].clone();
                        let normal =
                            kind == "response.completed" && is_normal_completed_status(&original);
                        let (matched, answer, call) = normalize(&mut event["response"]);
                        if projection.second { mark_final_messages(&mut event["response"]); }
                        match projection.terminal(&mut event["response"], normal) {
                            Ok(values) => for value in values { yield Ok(encode(value, &mut sequence)); },
                            Err(error) => {
                                observer.fail(&error).await;
                                yield Ok(encode(json!({"type":"response.failed","response":{"id":projection.id,"status":"failed","error":error}}), &mut sequence));
                                return;
                            }
                        }
                        if first.is_none() && matched && !answer && !call && !projection.saw_tool && normal {
                            first = Some(event["response"].clone());
                            let work = async {
                                let continuation = continuation.take().ok_or_else(|| failure("Browser continuation already consumed"))?;
                                let response = continuation(original).await.map_err(|error| failure(&error.to_string()))?;
                                response_stream(response).await
                            };
                            let next = if idle > 0 {
                                match tokio::time::timeout(Duration::from_secs(idle), work).await {
                                    Ok(result) => result,
                                    Err(_) => Err(failure("浏览器补取正文超过静默期")),
                                }
                            } else { work.await };
                            match next {
                                Ok(next) => {
                                    source = next;
                                    projection.second = true;
                                    projection.source_indices.clear();
                                    // 第二轮稀疏终态只能恢复本轮输出；跨轮合并由 merge_output 负责。
                                    projection.completed_items.clear();
                                    continue 'legs;
                                }
                                Err(error) => {
                                    observer.fail(&error).await;
                                    yield Ok(encode(json!({"type":"response.failed","response":{"id":projection.id,"status":"failed","error":error}}), &mut sequence));
                                    return;
                                }
                            }
                        }
                        if let Some(first) = &first {
                            if normal && !answer && !call && !projection.saw_tool {
                                event = json!({"type":"response.failed","response":{"id":projection.id,"status":"failed","error":failure("Provider ended the browser turn without an answer"),"usage":original["usage"]}});
                            } else { merge_output(first, &mut event["response"]); }
                        }
                        observer.finish(&event["response"], &original["id"]).await;
                        yield Ok(encode(event, &mut sequence));
                        return;
                    }
                    if kind == "error" {
                        observer.fail(event.get("error").unwrap_or(&event)).await;
                        yield Ok(encode(event, &mut sequence));
                        return;
                    }
                    match projection.event(event) {
                        Ok(values) => for value in values { yield Ok(encode(value, &mut sequence)); },
                        Err(error) => {
                            observer.fail(&error).await;
                            yield Ok(encode(json!({"type":"response.failed","response":{"id":projection.id,"status":"failed","error":error}}), &mut sequence));
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
