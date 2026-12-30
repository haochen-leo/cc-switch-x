//! 仅供本地压缩响应使用。普通对话不能改变隐藏引用的语义。
use super::sse::{append_utf8_safe, strip_sse_field, take_sse_block};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const OPEN: &str = "<oai-mem-citation>";
const CLOSE: &str = "</oai-mem-citation>";

fn unclosed(text: &str) -> Vec<usize> {
    let mut stack = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let open = text[pos..].find(OPEN).map(|n| pos + n);
        let close = text[pos..].find(CLOSE).map(|n| pos + n);
        match (open, close) {
            (Some(a), Some(b)) if b < a => {
                stack.pop();
                pos = b + CLOSE.len();
            }
            (Some(a), _) => {
                stack.push(a);
                pos = a + OPEN.len();
            }
            (_, Some(b)) => {
                stack.pop();
                pos = b + CLOSE.len();
            }
            _ => break,
        }
    }
    stack
}

fn sanitize(text: &str) -> String {
    let mut out = text.to_owned();
    for pos in unclosed(text).into_iter().rev() {
        out.replace_range(pos..pos + OPEN.len(), "[oai-mem-citation]");
    }
    out
}

/// 只遍历 Responses 的正文容器，不修改工具参数或其它业务字符串。
pub(crate) fn sanitize_response(value: &mut Value) {
    if value.get("type").and_then(Value::as_str) == Some("output_text") {
        if let Some(text) = value.get("text").and_then(Value::as_str).map(sanitize) {
            value["text"] = text.into();
        }
    }
    if let Some(text) = value
        .get("output_text")
        .and_then(Value::as_str)
        .map(sanitize)
    {
        value["output_text"] = text.into();
    }
    for key in ["output", "content"] {
        if let Some(parts) = value.get_mut(key).and_then(Value::as_array_mut) {
            for part in parts {
                sanitize_response(part);
            }
        }
    }
}

#[derive(Default)]
struct TextState {
    pending: String,
    template: Value,
}

impl TextState {
    fn drain(&mut self, finished: bool) -> String {
        if finished {
            return sanitize(&std::mem::take(&mut self.pending));
        }
        // 未知是否会闭合时必须暂存起始标签及其后文本；也暂存跨 delta 的标签前缀。
        let keep = unclosed(&self.pending).first().copied().unwrap_or_else(|| {
            (1..OPEN.len())
                .rev()
                .find(|n| self.pending.ends_with(&OPEN[..*n]))
                .map(|n| self.pending.len() - n)
                .unwrap_or(self.pending.len())
        });
        self.pending.drain(..keep).collect()
    }
}

/// 检查 Responses 响应体中是否包含至少一条非空的助手文本摘要。
///
/// Codex 本地压缩结束时不会执行本轮工具调用，而是直接从历史倒序提取最后一条
/// 助手消息作为摘要；若压缩回合仅产出工具调用或空正文却返回 `completed`，
/// 客户端会误把压缩前的旧进度消息当成整段上下文摘要。
pub(crate) fn response_has_assistant_summary(value: &Value) -> bool {
    if value
        .get("output_text")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
    {
        return true;
    }
    value
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(item_has_assistant_text))
}

fn item_has_assistant_text(item: &Value) -> bool {
    let is_message = item
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|t| t == "message");
    if !is_message {
        return false;
    }
    let is_assistant = item
        .get("role")
        .and_then(Value::as_str)
        .is_none_or(|role| role == "assistant");
    if !is_assistant {
        return false;
    }
    match item.get("content") {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(parts)) => parts.iter().any(part_has_non_empty_text),
        _ => false,
    }
}

fn part_has_non_empty_text(part: &Value) -> bool {
    let is_text_part = part
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|t| matches!(t, "output_text" | "text"));
    is_text_part
        && part
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
}

fn is_tool_call_item_type(item_type: Option<&str>) -> bool {
    item_type.is_some_and(|t| t.ends_with("_call"))
}

#[derive(Default)]
struct Guard {
    texts: BTreeMap<(u64, u64), TextState>,
    has_assistant_summary: bool,
    response_id: Option<String>,
    suppressed_tool_indices: BTreeSet<u64>,
    suppressed_tool_item_ids: BTreeSet<String>,
}

fn event_bytes(value: &Value) -> Bytes {
    Bytes::from(format!(
        "event: {}\ndata: {}\n\n",
        value["type"].as_str().unwrap_or("message"),
        value
    ))
}

impl Guard {
    fn flush(&mut self, output: Option<u64>, content: Option<u64>) -> Vec<Bytes> {
        let mut out = Vec::new();
        for (&(o, c), state) in &mut self.texts {
            if output.is_some_and(|v| v != o) || content.is_some_and(|v| v != c) {
                continue;
            }
            let text = state.drain(true);
            if !text.is_empty() {
                let mut event = state.template.clone();
                event["delta"] = text.into();
                out.push(event_bytes(&event));
            }
        }
        out
    }

    fn block(&mut self, block: &str) -> Vec<Bytes> {
        let raw = Bytes::from(format!("{block}\n\n"));
        let data = block
            .lines()
            .filter_map(|l| strip_sse_field(l, "data"))
            .collect::<Vec<_>>()
            .join("\n");
        if data.trim() == "[DONE]" {
            let mut out = self.flush(None, None);
            out.push(raw);
            return out;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(&data) else {
            return vec![raw];
        };
        let kind = value["type"].as_str().unwrap_or("").to_owned();
        if let Some(id) = value
            .get("response")
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
        {
            self.response_id = Some(id.to_owned());
        }
        let output = value.get("output_index").and_then(Value::as_u64);
        let content = value.get("content_index").and_then(Value::as_u64);
        let item_id = value.get("item_id").and_then(Value::as_str);

        // 本地压缩回合绝不执行工具：拦截工具调用输出项及其增量事件，
        // 避免重试或中止前将孤立 *_call 写入 Codex 会话历史。
        if matches!(
            kind.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) && is_tool_call_item_type(
            value
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str),
        ) {
            if let Some(idx) = output {
                self.suppressed_tool_indices.insert(idx);
            }
            if let Some(id) = value
                .get("item")
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
            {
                self.suppressed_tool_item_ids.insert(id.to_owned());
            }
            return Vec::new();
        }
        if kind.contains("tool_call")
            || kind.contains("function_call")
            || output.is_some_and(|idx| self.suppressed_tool_indices.contains(&idx))
            || item_id.is_some_and(|id| self.suppressed_tool_item_ids.contains(id))
        {
            return Vec::new();
        }

        if kind == "response.output_text.delta" {
            let delta = value["delta"].as_str().unwrap_or("");
            if !delta.trim().is_empty() {
                self.has_assistant_summary = true;
            }
            let state = self
                .texts
                .entry((output.unwrap_or(0), content.unwrap_or(0)))
                .or_default();
            state.pending.push_str(delta);
            state.template = value.clone();
            let text = state.drain(false);
            if text.is_empty() {
                return Vec::new();
            }
            value["delta"] = text.into();
            return vec![event_bytes(&value)];
        }
        let mut out = match kind.as_str() {
            "response.output_text.done" | "response.content_part.done" => {
                self.flush(output, content)
            }
            "response.output_item.done" => self.flush(output, None),
            "response.completed" | "response.incomplete" | "response.failed" => {
                self.flush(None, None)
            }
            _ => Vec::new(),
        };
        let before = value.clone();
        match kind.as_str() {
            "response.output_text.done" => {
                if let Some(text) = value["text"].as_str() {
                    if !text.trim().is_empty() {
                        self.has_assistant_summary = true;
                    }
                    value["text"] = sanitize(text).into();
                }
            }
            "response.content_part.done" => {
                if part_has_non_empty_text(&value["part"]) {
                    self.has_assistant_summary = true;
                }
                sanitize_response(&mut value["part"]);
            }
            "response.output_item.done" => {
                if item_has_assistant_text(&value["item"]) {
                    self.has_assistant_summary = true;
                }
                sanitize_response(&mut value["item"]);
            }
            "response.completed" | "response.incomplete" => {
                sanitize_response(&mut value["response"]);
                if response_has_assistant_summary(&value["response"]) {
                    self.has_assistant_summary = true;
                }
            }
            _ => {}
        }
        // 本轮本地压缩若没有产出任何非空助手摘要却以 completed 结束，
        // 必须改写为 response.failed（Codex 客户端会将其识别为可重试错误并中止错误替换），
        // 防止客户端倒序误取压缩前的旧进度消息覆盖整段上下文。
        if kind == "response.completed" && !self.has_assistant_summary {
            let failed = serde_json::json!({
                "type": "response.failed",
                "response": {
                    "id": self.response_id.clone().unwrap_or_default(),
                    "status": "failed",
                    "error": {
                        "code": "compaction_missing_summary",
                        "message": "Local compaction ended without an assistant summary"
                    }
                }
            });
            out.push(event_bytes(&failed));
            return out;
        }
        out.push(if value == before {
            raw
        } else {
            event_bytes(&value)
        });
        out
    }
}

// 暂存和刷尾会拆分 delta；对带序号的原生流重新连续编号，避免重复/倒退的序号。
fn renumber_event(event: Bytes, sequence: &mut Option<u64>) -> Bytes {
    let text = String::from_utf8_lossy(&event);
    let data = text
        .lines()
        .filter_map(|l| strip_sse_field(l, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(mut value) = serde_json::from_str::<Value>(&data) else {
        return event;
    };
    if sequence.is_none() {
        *sequence = value.get("sequence_number").and_then(Value::as_u64);
    }
    if let Some(next) = sequence {
        value["sequence_number"] = (*next).into();
        *next += 1;
        event_bytes(&value)
    } else {
        event
    }
}

pub(crate) fn guard_stream(
    stream: impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut guard = Guard::default();
        let mut buffer = String::new();
        let mut remainder = Vec::new();
        let mut sequence = None;
        tokio::pin!(stream);
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    append_utf8_safe(&mut buffer, &mut remainder, &bytes);
                    while let Some(block) = take_sse_block(&mut buffer) {
                        for event in guard.block(&block) { yield Ok(renumber_event(event, &mut sequence)); }
                    }
                }
                Err(error) => {
                    for event in guard.flush(None, None) { yield Ok(renumber_event(event, &mut sequence)); }
                    yield Err(error); return;
                }
            }
        }
        buffer.push_str(&String::from_utf8_lossy(&remainder));
        if !buffer.trim().is_empty() {
            for event in guard.block(&buffer) { yield Ok(renumber_event(event, &mut sequence)); }
        }
        for event in guard.flush(None, None) { yield Ok(renumber_event(event, &mut sequence)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn closed_pairs_and_suffix_survive() {
        let closed = "前<oai-mem-citation>引用</oai-mem-citation>后";
        assert_eq!(sanitize(closed), closed);
        assert_eq!(
            sanitize(&format!("{closed}<oai-mem-citation>完整摘要")),
            format!("{closed}[oai-mem-citation]完整摘要")
        );
    }

    #[tokio::test]
    async fn every_chunk_boundary_and_terminal_has_identical_text() {
        for end in [
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed",
            "EOF",
        ] {
            for text in [
                "摘要<oai-mem-citation>余下全部中文",
                "摘要<oai-mem-citation>引用</oai-mem-citation>正文",
            ] {
                for split in 0..=OPEN.len() {
                    let split = "摘要".len() + split;
                    let mut events = vec![
                        json!({"type":"response.output_text.delta","delta":&text[..split]}),
                        json!({"type":"response.output_text.delta","delta":&text[split..]}),
                    ];
                    if end != "EOF" {
                        events.push(json!({"type":end,"text":text,"part":{"type":"output_text","text":text},"item":{"content":[{"type":"output_text","text":text}]},"response":{"output":[{"content":[{"type":"output_text","text":text}]}]}}));
                    }
                    let wire: Vec<u8> = events
                        .iter()
                        .flat_map(|v| event_bytes(v).to_vec())
                        .collect();
                    // 真实字节流：同时跨 SSE、JSON、UTF-8 边界，不使用网络 Mock。
                    let chunks = wire
                        .chunks(7)
                        .map(|v| Ok(Bytes::copy_from_slice(v)))
                        .collect::<Vec<_>>();
                    let out = guard_stream(futures::stream::iter(chunks))
                        .collect::<Vec<_>>()
                        .await;
                    let merged = out
                        .into_iter()
                        .map(|b| String::from_utf8(b.unwrap().to_vec()).unwrap())
                        .collect::<String>();
                    let values = merged
                        .lines()
                        .filter_map(|l| l.strip_prefix("data: "))
                        .map(|v| serde_json::from_str::<Value>(v).unwrap())
                        .collect::<Vec<_>>();
                    let deltas = values
                        .iter()
                        .filter(|v| v["type"] == "response.output_text.delta")
                        .map(|v| v["delta"].as_str().unwrap())
                        .collect::<String>();
                    assert_eq!(deltas, sanitize(text), "{end} split={split}");
                    if end != "EOF" {
                        let last = values.last().unwrap();
                        let actual = match end {
                            "response.output_text.done" => &last["text"],
                            "response.content_part.done" => &last["part"]["text"],
                            "response.output_item.done" => &last["item"]["content"][0]["text"],
                            _ => &last["response"]["output"][0]["content"][0]["text"],
                        };
                        assert_eq!(actual.as_str().unwrap(), deltas);
                    }
                }
            }
        }
    }
    #[tokio::test]
    #[ignore = "requires a private readonly rollout snapshot via CC_SWITCH_CITATION_SAMPLES"]
    async fn readonly_rollout_citation_samples_preserve_all_summary_text() {
        let path = std::env::var("CC_SWITCH_CITATION_SAMPLES").expect("set snapshot path");
        let samples: Vec<Value> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(!samples.is_empty());
        let mut paired = 0;
        let mut repaired = 0;
        for sample in samples {
            let text = sample["text"].as_str().unwrap();
            let fixed = sanitize(text);
            let unmatched = unclosed(text).len();
            if unmatched == 0 {
                paired += 1;
                assert_eq!(fixed.as_bytes(), text.as_bytes());
            } else {
                repaired += 1;
                assert_eq!(
                    text.len() - fixed.len(),
                    unmatched * (OPEN.len() - "[oai-mem-citation]".len())
                );
            }
            // 除了 18 字节起始标签替换成等长可见标记，正文必须逐字节保留。
            assert_eq!(
                text.replace(OPEN, "").replace("[oai-mem-citation]", ""),
                fixed.replace(OPEN, "").replace("[oai-mem-citation]", "")
            );
            // 按 Unicode 标量拆分，避免测试本身引入无效 UTF-8。
            let wire = text.chars().collect::<Vec<_>>().chunks(113).map(|chars| event_bytes(&json!({"type":"response.output_text.delta","delta":chars.iter().collect::<String>()}))).collect::<Vec<_>>();
            let output = guard_stream(futures::stream::iter(
                wire.into_iter().map(Ok::<_, std::io::Error>),
            ))
            .collect::<Vec<_>>()
            .await;
            let merged = output
                .into_iter()
                .map(|v| String::from_utf8(v.unwrap().to_vec()).unwrap())
                .collect::<String>();
            let delta = merged
                .lines()
                .filter_map(|l| l.strip_prefix("data: "))
                .map(|line| {
                    serde_json::from_str::<Value>(line).unwrap()["delta"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect::<String>();
            assert_eq!(delta, fixed);
        }
        assert!(paired > 0 && repaired > 0);
        eprintln!(
            "readonly rollout precheck: paired={paired}, repaired={repaired}, lost_text_bytes=0"
        );
    }

    #[tokio::test]
    async fn tool_only_compaction_emits_failed_and_suppresses_tool_calls() {
        // 复现 12/30 gpt-6.3-astra / gpt-6.1-sol 本地压缩真实故障形态：
        // 仅返回 reasoning + custom_tool_call + response.completed，无任何助手摘要。
        let events = vec![
            json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_tool_only", "status": "in_progress"}}),
            json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0, "item": {"id": "rs_1", "type": "reasoning", "summary": []}}),
            json!({"type": "response.output_item.done", "sequence_number": 2, "output_index": 0, "item": {"id": "rs_1", "type": "reasoning", "summary": []}}),
            json!({"type": "response.output_item.added", "sequence_number": 3, "output_index": 1, "item": {"id": "ctc_1", "type": "custom_tool_call", "call_id": "call_1", "name": "exec", "input": ""}}),
            json!({"type": "response.custom_tool_call_input.delta", "sequence_number": 4, "output_index": 1, "item_id": "ctc_1", "delta": "tools.exec_command({})"}),
            json!({"type": "response.output_item.done", "sequence_number": 5, "output_index": 1, "item": {"id": "ctc_1", "type": "custom_tool_call", "call_id": "call_1", "name": "exec", "input": "tools.exec_command({})"}}),
            json!({"type": "response.completed", "sequence_number": 6, "response": {"id": "resp_tool_only", "status": "completed", "output": [{"id": "ctc_1", "type": "custom_tool_call", "name": "exec"}]}}),
        ];
        let wire: Vec<u8> = events
            .iter()
            .flat_map(|v| event_bytes(v).to_vec())
            .collect();
        let chunks = wire
            .chunks(19)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect::<Vec<_>>();
        let out = guard_stream(futures::stream::iter(chunks))
            .collect::<Vec<_>>()
            .await;
        let merged = out
            .into_iter()
            .map(|b| String::from_utf8(b.unwrap().to_vec()).unwrap())
            .collect::<String>();
        let values = merged
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|v| serde_json::from_str::<Value>(v).unwrap())
            .collect::<Vec<_>>();

        assert!(
            !values.iter().any(|v| v["type"] == "response.completed"),
            "无助手摘要的本地压缩不得发出 response.completed"
        );
        assert!(
            !values.iter().any(|v| {
                v["item"]["type"]
                    .as_str()
                    .is_some_and(|t| t.ends_with("_call"))
                    || v["type"].as_str().is_some_and(|t| t.contains("tool_call"))
            }),
            "不得向下游转发孤立工具调用事件"
        );
        let last = values.last().expect("terminal event");
        assert_eq!(last["type"], "response.failed");
        assert_eq!(last["response"]["id"], "resp_tool_only");
        assert_eq!(
            last["response"]["error"]["code"],
            "compaction_missing_summary"
        );
        let seqs: Vec<u64> = values
            .iter()
            .map(|v| v["sequence_number"].as_u64().expect("sequence_number"))
            .collect();
        assert_eq!(seqs, (0..seqs.len() as u64).collect::<Vec<_>>());
    }

    #[test]
    fn non_streaming_summary_detection_rejects_tool_only_and_accepts_assistant_message() {
        let tool_only = json!({
            "id": "resp_1",
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": []},
                {"type": "custom_tool_call", "name": "exec", "input": "ls"}
            ]
        });
        assert!(!response_has_assistant_summary(&tool_only));

        let with_summary = json!({
            "id": "resp_2",
            "status": "completed",
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "已完成定位并汇总进展。"}]}
            ]
        });
        assert!(response_has_assistant_summary(&with_summary));
    }
}
