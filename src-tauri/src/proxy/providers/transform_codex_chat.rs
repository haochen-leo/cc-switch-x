//! Codex Responses ↔ OpenAI Chat Completions conversion.
//!
//! This module is used when the Codex client talks to CC Switch through the
//! Responses API, while the selected upstream provider only exposes an
//! OpenAI-compatible Chat Completions endpoint.

use super::codex_chat_common::{
    append_reasoning_content, extract_reasoning_field_text, extract_reasoning_summary_text,
    response_function_call_item, response_function_call_item_with_namespace,
    split_leading_think_block,
};
use crate::provider::CodexChatReasoningConfig;
use crate::proxy::{
    error::ProxyError,
    json_canonical::{
        canonical_json_string, canonicalize_json_string_if_parseable, canonicalize_tool_arguments,
        short_sha256_hex,
    },
    sse::{append_utf8_safe, strip_sse_field, take_sse_block},
    tool_media::{
        chat_file_from_input_file, flush_pending_chat_tool_media, plan_chat_tool_output_media,
        queue_chat_tool_output_media, strip_and_clamp_media_from_tool_value, ToolMediaScope,
        TOOL_RESULT_MEDIA_MOVED_MARKER,
    },
};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const EXTRA_CHAT_PASSTHROUGH_FIELDS: &[&str] = &[
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "metadata",
    "n",
    "parallel_tool_calls",
    "presence_penalty",
    "response_format",
    "seed",
    "service_tier",
    "stop",
    "stream_options",
    "top_logprobs",
    "user",
];

const TOOL_SEARCH_PROXY_NAME: &str = "tool_search";
const CUSTOM_TOOL_INPUT_FIELD: &str = "input";
const CHAT_TOOL_NAME_MAX_LEN: usize = 64;
const RESPONSES_ID_MAX_LEN: usize = 64;
const CUSTOM_TOOL_INPUT_DESCRIPTION: &str = "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description.";
const CUSTOM_TOOL_PRESERVED_METADATA_HEADING: &str = "Original tool definition:";

/// Normalize replay metadata before forwarding mixed-provider history to a
/// native Responses upstream.
pub(crate) fn normalize_replayed_item_ids_for_responses_upstream(body: &mut Value) -> usize {
    normalize_replayed_item_ids_for_responses_upstream_with_policy(
        body,
        ReplayedReasoningIdPolicy::Canonicalize,
        true,
    )
}

/// Normalize replay metadata for the OpenAI private Responses contract.
///
/// This covers the official Codex backend and GPT-named upstream relays.
/// The contract does not persist cc-switch generated client replay IDs.
/// Plain reasoning items must therefore drop their client-controlled identity
/// instead of being rewritten; other item types still get canonical prefixes.
pub(crate) fn normalize_official_replayed_item_ids_for_responses_upstream(
    body: &mut Value,
) -> usize {
    normalize_replayed_item_ids_for_responses_upstream_with_policy(
        body,
        ReplayedReasoningIdPolicy::StripPlainReasoningIdentity,
        false,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayedReasoningIdPolicy {
    Canonicalize,
    StripPlainReasoningIdentity,
}

fn normalize_replayed_item_ids_for_responses_upstream_with_policy(
    body: &mut Value,
    reasoning_policy: ReplayedReasoningIdPolicy,
    synthesize_standalone_function_outputs: bool,
) -> usize {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };

    let mut changed = if synthesize_standalone_function_outputs {
        synthesize_named_function_call_output_pairs(input)
    } else {
        0
    };
    for (index, item) in input.iter_mut().enumerate() {
        if let Some(call_id) = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|call_id| call_id.len() > RESPONSES_ID_MAX_LEN)
        {
            // 原生 Responses 同样限制 call_id 长度；调用和结果必须使用相同的
            // 确定性映射，才能保留跨模型回放时的工具配对关系。
            item["call_id"] = json!(format!(
                "call_ccswitch_{}",
                short_sha256_hex(call_id.as_bytes())
            ));
            changed += 1;
        }
        let item_type = item.get("type").and_then(Value::as_str);
        if item_type == Some("reasoning")
            && item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        {
            continue;
        }
        let is_reasoning = item_type == Some("reasoning");
        if is_reasoning
            && reasoning_policy == ReplayedReasoningIdPolicy::StripPlainReasoningIdentity
        {
            if let Some(object) = item.as_object_mut() {
                let removed_id = object.remove("id").is_some();
                let removed_status = object.remove("status").is_some();
                // Third-party Responses providers can return plaintext reasoning_text.
                // The OpenAI private contract rejects nonempty reasoning.content on replay.
                let cleared_content = object
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|content| !content.is_empty());
                if cleared_content {
                    object.insert("content".to_string(), Value::Null);
                }
                changed += usize::from(removed_id || removed_status || cleared_content);
            }
            continue;
        }
        let Some(required_prefix) = item_type.and_then(|item_type| match item_type {
            "additional_tools" => Some("at_"),
            "message" => Some("msg_"),
            "agent_message" => Some("amsg_"),
            "reasoning" => Some("rs_"),
            "local_shell_call" => Some("lsh_"),
            "function_call" => Some("fc_"),
            "function_call_output" => Some("fco_"),
            "custom_tool_call" => Some("ctc_"),
            "custom_tool_call_output" => Some("ctco_"),
            "tool_search_call" => Some("tsc_"),
            "tool_search_output" => Some("tso_"),
            "web_search_call" => Some("ws_"),
            "image_generation_call" => Some("ig_"),
            "compaction" | "context_compaction" => Some("cmp_"),
            _ => None,
        }) else {
            continue;
        };

        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        if !id.is_empty() && id.starts_with(required_prefix) && is_canonical_responses_item_id(id) {
            continue;
        }

        let id_seed = if id.is_empty() {
            // Empty IDs are common in compacted/forked Codex history. The input
            // index keeps otherwise identical messages unique for this request;
            // content hashing preserves the ID across retries with the same body.
            format!(
                "{required_prefix}:input[{index}]:{}",
                canonical_json_string(item)
            )
        } else {
            id.to_string()
        };
        item["id"] = json!(format!(
            "{required_prefix}ccswitch_{}",
            short_sha256_hex(id_seed.as_bytes())
        ));
        changed += 1;
    }

    changed
}

/// Codex can start or steer a turn with a named standalone
/// `function_call_output`. App-server intentionally emits these without a
/// `call_id`, and namespaces are open-ended and optional (`codex_app`,
/// `codex_tui`, MCP integrations, etc.). Strict third-party upstreams require
/// every tool result to have a `call_id` with a preceding function call.
/// Repair only named outputs that lack that pair at the request boundary; do
/// not rewrite already-paired or unnamed tool history.
pub(crate) fn synthesize_named_function_call_output_pairs(input: &mut Vec<Value>) -> usize {
    let mut changed = 0;
    let mut seen_function_call_ids: HashSet<String> = HashSet::new();
    let mut repaired = Vec::with_capacity(input.len());

    for (index, mut item) in std::mem::take(input).into_iter().enumerate() {
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            if let Some(call_id) = response_call_id(&item) {
                seen_function_call_ids.insert(call_id);
            }
            repaired.push(item);
            continue;
        }

        if is_named_function_call_output(&item) {
            let existing_call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let needs_pair = existing_call_id
                .as_ref()
                .is_none_or(|call_id| !seen_function_call_ids.contains(call_id));

            if needs_pair {
                let seed = function_call_output_pair_seed(&item, index);
                let call_id = existing_call_id.unwrap_or_else(|| {
                    format!("call_ccswitch_{}", short_sha256_hex(seed.as_bytes()))
                });
                if item.get("call_id").and_then(Value::as_str) != Some(call_id.as_str()) {
                    item["call_id"] = json!(call_id);
                    changed += 1;
                }

                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let namespace = item.get("namespace").and_then(Value::as_str);
                let synthetic_id = format!(
                    "fc_ccswitch_{}",
                    short_sha256_hex(format!("synthetic_function_call:{seed}").as_bytes())
                );
                repaired.push(response_function_call_item_with_namespace(
                    &synthetic_id,
                    "completed",
                    item.get("call_id").and_then(Value::as_str).unwrap_or(""),
                    name,
                    namespace,
                    "{}",
                    None,
                ));
                if let Some(call_id) = response_call_id(repaired.last().unwrap()) {
                    seen_function_call_ids.insert(call_id);
                }
                changed += 1;
            }
        }

        repaired.push(item);
    }

    *input = repaired;
    changed
}

fn response_call_id(item: &Value) -> Option<String> {
    item.get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn function_call_output_pair_seed(item: &Value, index: usize) -> String {
    item.get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "function_call_output:input[{index}]:{}",
                canonical_json_string(item)
            )
        })
}

fn is_named_function_call_output(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
        return false;
    }
    item.get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty())
}

/// Normalize third-party native Responses output before Codex records it as
/// replay history. Chat bridges already rebuild canonical IDs on entry; this
/// applies the same target shape to native Responses providers.
pub(crate) fn normalize_response_output_item_ids(value: &mut Value) -> usize {
    let mut state = ResponseOutputIdNormalizationState::default();
    normalize_response_output_item_ids_with_state(value, &mut state)
}

pub(crate) fn create_response_output_id_normalize_sse_stream<E>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    E: std::error::Error + Send + 'static,
{
    async_stream::stream! {
        let mut buffer = String::new();
        let mut utf8_remainder: Vec<u8> = Vec::new();
        let mut state = ResponseOutputIdNormalizationState::default();

        tokio::pin!(stream);

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    append_utf8_safe(&mut buffer, &mut utf8_remainder, &bytes);
                    while let Some(block) = take_sse_block(&mut buffer) {
                        if block.trim().is_empty() {
                            continue;
                        }
                        yield Ok(normalize_response_output_id_sse_block(&block, &mut state));
                    }
                }
                Err(e) => {
                    yield Err(std::io::Error::other(e.to_string()));
                    return;
                }
            }
        }

        if !utf8_remainder.is_empty() {
            buffer.push_str(&String::from_utf8_lossy(&utf8_remainder));
        }
        let tail = std::mem::take(&mut buffer);
        if !tail.trim().is_empty() {
            yield Ok(normalize_response_output_id_sse_block(&tail, &mut state));
        }
    }
}

#[derive(Debug, Default)]
struct ResponseOutputIdNormalizationState {
    id_map: HashMap<(Option<u64>, String), String>,
    output_index: Option<u64>,
}

fn normalize_response_output_item_ids_with_state(
    value: &mut Value,
    state: &mut ResponseOutputIdNormalizationState,
) -> usize {
    let mut changed = 0;
    if let Some(output) = value.get_mut("output").and_then(Value::as_array_mut) {
        for (index, item) in output.iter_mut().enumerate() {
            state.output_index = Some(index as u64);
            if normalize_response_output_item_id(item, state).is_some() {
                changed += 1;
            }
        }
    }
    if let Some(response) = value.get_mut("response") {
        changed += normalize_response_output_item_ids_with_state(response, state);
    }
    changed
}

fn normalize_response_output_item_id(
    item: &mut Value,
    state: &mut ResponseOutputIdNormalizationState,
) -> Option<(String, String)> {
    let old_id = item.get("id").and_then(Value::as_str)?.to_string();
    if old_id.trim().is_empty() {
        return None;
    }
    let key = (state.output_index, old_id.clone());
    // An added event may not carry ciphertext until done/completed. Keep the
    // first ID decision for that item throughout its lifecycle.
    if let Some(new_id) = state.id_map.get(&key) {
        if new_id == &old_id {
            return None;
        }
        let new_id = new_id.clone();
        item["id"] = json!(new_id);
        return Some((old_id, new_id));
    }
    if item.get("type").and_then(Value::as_str) == Some("reasoning")
        && item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        state.id_map.insert(key, old_id);
        return None;
    }
    let required_prefix = item
        .get("type")
        .and_then(Value::as_str)
        .and_then(response_output_item_required_id_prefix)?;
    normalize_item_id_with_state(item, required_prefix, state)
}

fn normalize_item_id_with_state(
    item: &mut Value,
    required_prefix: &str,
    state: &mut ResponseOutputIdNormalizationState,
) -> Option<(String, String)> {
    let old_id = item.get("id").and_then(Value::as_str)?.to_string();
    if old_id.trim().is_empty() {
        return None;
    }
    let reused = state
        .id_map
        .keys()
        .any(|(index, raw)| raw == &old_id && *index != state.output_index);
    if !reused && old_id.starts_with(required_prefix) && is_canonical_responses_item_id(&old_id) {
        state
            .id_map
            .insert((state.output_index, old_id.clone()), old_id);
        return None;
    }
    let seed = if reused {
        format!("{:?}:{old_id}", state.output_index)
    } else {
        old_id.clone()
    };
    let new_id = state
        .id_map
        .entry((state.output_index, old_id.clone()))
        .or_insert_with(|| normalized_responses_item_id(required_prefix, &seed))
        .clone();
    item["id"] = json!(new_id.clone());
    Some((old_id, new_id))
}

fn normalized_responses_item_id(required_prefix: &str, old_id: &str) -> String {
    format!(
        "{required_prefix}ccswitch_{}",
        short_sha256_hex(old_id.as_bytes())
    )
}

/// Responses item IDs accept at most 64 ASCII letters, digits, underscores,
/// and dashes. Upstream tool_call ids and replayed
/// history ids have been observed carrying non-ASCII model output or
/// long MCP tool names, so a matching prefix alone is insufficient.
fn is_canonical_responses_item_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= RESPONSES_ID_MAX_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn response_output_item_required_id_prefix(item_type: &str) -> Option<&'static str> {
    if item_type == "reasoning" {
        return Some("rs_");
    }
    responses_item_required_id_prefix(item_type)
}

fn responses_item_required_id_prefix(item_type: &str) -> Option<&'static str> {
    match item_type {
        "additional_tools" => Some("at_"),
        "message" => Some("msg_"),
        "agent_message" => Some("amsg_"),
        "reasoning" => Some("rs_"),
        "local_shell_call" => Some("lsh_"),
        "function_call" => Some("fc_"),
        "function_call_output" => Some("fco_"),
        "custom_tool_call" => Some("ctc_"),
        "custom_tool_call_output" => Some("ctco_"),
        "tool_search_call" => Some("tsc_"),
        "tool_search_output" => Some("tso_"),
        "web_search_call" => Some("ws_"),
        "image_generation_call" => Some("ig_"),
        "compaction" | "context_compaction" => Some("cmp_"),
        _ => None,
    }
}

fn normalize_response_output_id_sse_block(
    block: &str,
    state: &mut ResponseOutputIdNormalizationState,
) -> Bytes {
    let mut event_name: Option<&str> = None;
    let mut http_status: Option<u16> = None;
    let mut data_parts: Vec<&str> = Vec::new();
    for line in block.lines() {
        if let Some(event) = strip_sse_field(line, "event") {
            event_name = Some(event.trim());
        }
        if let Some(status) = strip_sse_status_comment(line) {
            http_status = Some(status);
        }
        if let Some(data) = strip_sse_field(line, "data") {
            data_parts.push(data);
        }
    }

    if data_parts.is_empty() {
        return Bytes::from(format!("{block}\n\n"));
    }

    let data = data_parts.join("\n");
    if data.trim() == "[DONE]" {
        return Bytes::from(format!("{block}\n\n"));
    }

    let mut event: Value = match serde_json::from_str(&data) {
        Ok(value) => value,
        Err(_) => return Bytes::from(format!("{block}\n\n")),
    };

    if event_name == Some("error") && event.get("type").and_then(Value::as_str).is_none() {
        return normalize_upstream_error_event(&event, http_status);
    }

    if normalize_response_output_id_sse_event(&mut event, state) == 0 {
        return Bytes::from(format!("{block}\n\n"));
    }

    let normalized = serde_json::to_string(&event).unwrap_or(data);
    let mut out = String::new();
    if let Some(name) = event_name {
        out.push_str("event: ");
        out.push_str(name);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&normalized);
    out.push_str("\n\n");
    Bytes::from(out)
}

fn strip_sse_status_comment(line: &str) -> Option<u16> {
    let value = line.strip_prefix(':')?.strip_prefix("HTTP_STATUS/")?.trim();
    value.parse().ok()
}

fn normalize_upstream_error_event(event: &Value, http_status: Option<u16>) -> Bytes {
    let error = event.get("error").unwrap_or(event);
    let code = error
        .get("code")
        .or_else(|| event.get("code"))
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .map(ToString::to_string);
    let message = error
        .get("message")
        .or_else(|| event.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| "Responses upstream returned an error".to_string());
    let error_type = error
        .get("type")
        .or_else(|| event.get("type"))
        .and_then(Value::as_str)
        .filter(|error_type| !error_type.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if http_status.is_some_and(|status| (400..500).contains(&status)) {
                "invalid_request_error".to_string()
            } else {
                "server_error".to_string()
            }
        });

    let mut error_value = json!({
        "type": error_type,
        "message": message
    });
    if let Some(code) = code {
        error_value["code"] = json!(code);
    }
    let response = json!({
        "id": format!(
            "resp_ccswitch_failed_{}",
            short_sha256_hex(
                canonical_json_string(&error_value).as_bytes()
            )
        ),
        "object": "response",
        "created_at": 0,
        "status": "failed",
        "error": error_value
    });

    super::codex_responses_sse::response_failed(&response)
}

fn normalize_response_output_id_sse_event(
    event: &mut Value,
    state: &mut ResponseOutputIdNormalizationState,
) -> usize {
    let mut changed = 0;
    state.output_index = event.get("output_index").and_then(Value::as_u64);
    if let Some(item) = event.get_mut("item") {
        if let Some((old_id, new_id)) = normalize_response_output_item_id(item, state) {
            if event.get("item_id").and_then(Value::as_str) == Some(old_id.as_str()) {
                event["item_id"] = json!(new_id);
                changed += 1;
            }
            changed += 1;
        }
    }
    if let Some(item_id) = event.get("item_id").and_then(Value::as_str).and_then(|id| {
        state
            .id_map
            .get(&(state.output_index, id.to_string()))
            .cloned()
            .or_else(|| {
                // Events without output_index can only use an unambiguous mapping.
                let mut matches = state
                    .id_map
                    .iter()
                    .filter(|((_, raw), _)| raw == id)
                    .map(|(_, value)| value);
                let first = matches.next()?;
                matches.all(|value| value == first).then(|| first.clone())
            })
    }) {
        event["item_id"] = json!(item_id);
        changed += 1;
    }
    changed + normalize_response_output_item_ids_with_state(event, state)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexToolKind {
    Function,
    Namespace,
    Custom,
    ToolSearch,
}

#[derive(Debug, Clone)]
pub(crate) struct CodexToolSpec {
    pub(crate) kind: CodexToolKind,
    pub(crate) name: String,
    pub(crate) namespace: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CodexToolContext {
    chat_tools: Vec<Value>,
    seen_chat_names: HashSet<String>,
    chat_name_to_spec: HashMap<String, CodexToolSpec>,
    namespace_name_to_chat_name: HashMap<(String, String), String>,
}

impl CodexToolContext {
    pub(crate) fn chat_tools(&self) -> &[Value] {
        &self.chat_tools
    }

    pub(crate) fn lookup_chat_name(&self, chat_name: &str) -> Option<&CodexToolSpec> {
        self.chat_name_to_spec.get(chat_name)
    }

    pub(crate) fn is_tool_search_chat_name(&self, name: &str) -> bool {
        self.lookup_chat_name(name)
            .is_some_and(|spec| spec.kind == CodexToolKind::ToolSearch)
    }

    pub(crate) fn is_custom_tool_chat_name(&self, chat_name: &str) -> bool {
        self.lookup_chat_name(chat_name)
            .is_some_and(|spec| matches!(&spec.kind, CodexToolKind::Custom))
    }

    pub(crate) fn chat_name_for_response_function(
        &self,
        name: &str,
        namespace: Option<&str>,
    ) -> String {
        if let Some(namespace) = namespace.filter(|value| !value.is_empty()) {
            if let Some(chat_name) = self
                .namespace_name_to_chat_name
                .get(&(namespace.to_string(), name.to_string()))
            {
                return chat_name.clone();
            }
            return flatten_namespace_tool_name(namespace, name);
        }

        name.to_string()
    }

    fn add_chat_tool(&mut self, chat_name: String, spec: CodexToolSpec, chat_tool: Value) {
        if chat_name.trim().is_empty() || self.seen_chat_names.contains(&chat_name) {
            return;
        }
        self.seen_chat_names.insert(chat_name.clone());
        if let Some(namespace) = spec.namespace.as_ref() {
            self.namespace_name_to_chat_name
                .insert((namespace.clone(), spec.name.clone()), chat_name.clone());
        }
        self.chat_name_to_spec.insert(chat_name, spec);
        self.chat_tools.push(chat_tool);
    }

    fn add_function_tool(&mut self, tool: &Value, namespace: Option<&str>) {
        let Some(original_name) = responses_tool_name(tool) else {
            return;
        };
        let chat_name = namespace
            .map(|namespace| flatten_namespace_tool_name(namespace, &original_name))
            .unwrap_or_else(|| original_name.clone());

        let Some(chat_tool) = responses_function_tool_to_chat_tool(tool, &chat_name) else {
            return;
        };
        let spec = CodexToolSpec {
            kind: if namespace.is_some() {
                CodexToolKind::Namespace
            } else {
                CodexToolKind::Function
            },
            name: original_name,
            namespace: namespace.map(ToString::to_string),
        };
        self.add_chat_tool(chat_name, spec, chat_tool);
    }

    fn add_custom_tool(&mut self, tool: &Value) {
        let Some(name) = responses_tool_name(tool) else {
            return;
        };
        let description = json!(responses_custom_tool_description(tool));
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {
                        CUSTOM_TOOL_INPUT_FIELD: {
                            "type": "string",
                            "description": CUSTOM_TOOL_INPUT_DESCRIPTION
                        }
                    },
                    "required": [CUSTOM_TOOL_INPUT_FIELD]
                }
            }
        });
        let spec = CodexToolSpec {
            kind: CodexToolKind::Custom,
            name: name.clone(),
            namespace: None,
        };
        self.add_chat_tool(name, spec, chat_tool);
    }

    fn add_tool_search_tool(&mut self, tool: &Value) {
        let description = tool.get("description").cloned().unwrap_or_else(|| {
            json!("Search and load Codex tools, plugins, connectors, and MCP namespaces for the current task.")
        });
        let parameters = tool.get("parameters").cloned().unwrap_or_else(|| {
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query for tools or connectors to load."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of tool groups to return."
                    }
                },
                "required": ["query"]
            })
        });
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": TOOL_SEARCH_PROXY_NAME,
                "description": description,
                "parameters": parameters
            }
        });
        let spec = CodexToolSpec {
            kind: CodexToolKind::ToolSearch,
            name: TOOL_SEARCH_PROXY_NAME.to_string(),
            namespace: None,
        };
        self.add_chat_tool(TOOL_SEARCH_PROXY_NAME.to_string(), spec, chat_tool);
    }

    fn add_namespace_tool(&mut self, namespace_tool: &Value) {
        let Some(namespace) = namespace_tool.get("name").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(children) = namespace_tool
            .get("tools")
            .or_else(|| namespace_tool.get("children"))
            .and_then(|v| v.as_array())
        else {
            return;
        };

        for child in children {
            if child.get("type").and_then(|v| v.as_str()) == Some("function") {
                self.add_function_tool(child, Some(namespace));
            }
        }
    }

    fn add_response_tool(&mut self, tool: &Value) {
        match tool {
            Value::String(name) => {
                self.add_custom_tool(&json!({
                    "type": "custom",
                    "name": name
                }));
            }
            Value::Object(_) => match tool.get("type").and_then(|v| v.as_str()) {
                Some("function") => self.add_function_tool(tool, None),
                Some("custom") => self.add_custom_tool(tool),
                Some("tool_search") => self.add_tool_search_tool(tool),
                Some("namespace") => self.add_namespace_tool(tool),
                _ => {}
            },
            _ => {}
        }
    }
}

pub(crate) fn build_codex_tool_context_from_request(body: &Value) -> CodexToolContext {
    let mut context = CodexToolContext::default();

    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            context.add_response_tool(tool);
        }
    }

    if let Some(input) = body.get("input") {
        collect_input_declared_tools(input, &mut context);
    }

    context
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request.
#[allow(dead_code)]
pub fn responses_to_chat_completions(body: Value) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning(body, None)
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request,
/// using provider-declared Codex Chat reasoning capabilities when available.
pub fn responses_to_chat_completions_with_reasoning(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
) -> Result<Value, ProxyError> {
    responses_to_chat_completions_prepared(body, reasoning_config)
}

/// Convert an OpenAI Responses request using provider-declared reasoning capabilities.
pub(crate) fn responses_to_chat_completions_prepared(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
) -> Result<Value, ProxyError> {
    let mut result = json!({});
    let tool_context = build_codex_tool_context_from_request(&body);

    if let Some(model) = body.get("model") {
        result["model"] = model.clone();
    }

    let mut messages = Vec::new();
    if let Some(instructions) = body.get("instructions") {
        let instructions = instruction_text(instructions);
        if !instructions.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": instructions
            }));
        }
    }

    if let Some(input) = body.get("input") {
        append_responses_input_as_chat_messages(input, &mut messages, &tool_context)?;
    }
    let messages = collapse_system_messages_to_head(messages);
    result["messages"] = json!(messages);

    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(max_tokens) = body.get("max_output_tokens") {
        if super::transform::is_openai_o_series(model.rsplit('/').next().unwrap_or(model))
            || model
                .rsplit('/')
                .next()
                .unwrap_or(model)
                .starts_with("gpt-5")
        {
            result["max_completion_tokens"] = max_tokens.clone();
        } else {
            result["max_tokens"] = max_tokens.clone();
        }
    }
    if let Some(max_tokens) = body.get("max_tokens") {
        result["max_tokens"] = max_tokens.clone();
    }
    if let Some(max_tokens) = body.get("max_completion_tokens") {
        result["max_completion_tokens"] = max_tokens.clone();
    }

    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = body.get(key) {
            result[key] = value.clone();
        }
    }

    apply_reasoning_options(&mut result, &body, model, reasoning_config);

    let tools = tool_context.chat_tools();
    if !tools.is_empty() {
        result["tools"] = json!(tools);
    }

    if let Some(tool_choice) = body.get("tool_choice") {
        result["tool_choice"] = responses_tool_choice_to_chat(tool_choice, &tool_context);
    }

    for key in EXTRA_CHAT_PASSTHROUGH_FIELDS {
        if let Some(value) = body.get(*key) {
            result[*key] = value.clone();
        }
    }

    // Strict OpenAI-compatible upstreams (vLLM, enterprise gateways) reject
    // requests that carry tool_choice or parallel_tool_calls without a non-empty
    // tools array. Drop both fields when tools ended up absent or empty after
    // conversion to avoid 503/400 from such providers.
    let has_tools = result
        .get("tools")
        .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
    if !has_tools {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("tool_choice");
            obj.remove("parallel_tool_calls");
        }
    }
    // OpenAI 兼容上游在流式下默认不在 SSE 里返回 usage，必须显式声明
    // include_usage 才会在末尾吐 usage chunk。Codex CLI 用 Responses 协议、
    // 自身不带 stream_options，缺这一注入会导致 kimi/MiniMax 等第三方流式请求的
    // token/成本/缓存命中率全部漏记（input/output/cache 全为 0）。
    // 与 Claude→openai_chat 路径共用同一 helper，保证两个客户端方向一致。
    super::transform::inject_openai_stream_include_usage(&mut result);

    Ok(result)
}

fn apply_reasoning_options(
    result: &mut Value,
    body: &Value,
    model: &str,
    config: Option<&CodexChatReasoningConfig>,
) {
    let Some(config) = config else {
        if super::transform::supports_reasoning_effort(model) {
            if let Some(effort) = body.pointer("/reasoning/effort") {
                result["reasoning_effort"] = effort.clone();
            }
        }
        return;
    };

    let supports_effort = config.supports_effort.unwrap_or(false);
    let supports_thinking = config.supports_thinking.unwrap_or(false) || supports_effort;
    let Some(reasoning_enabled) = reasoning_requested(body) else {
        return;
    };

    if supports_thinking {
        match config
            .thinking_param
            .as_deref()
            .unwrap_or("thinking")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "thinking" => {
                result["thinking"] = json!({
                    "type": if reasoning_enabled { "enabled" } else { "disabled" }
                });
            }
            "enable_thinking" => {
                result["enable_thinking"] = json!(reasoning_enabled);
            }
            "reasoning_split" => {
                result["reasoning_split"] = json!(reasoning_enabled);
            }
            _ => {}
        }
    }

    // effort_param 在 early return 之前算出：reasoning.effort 形态的「显式关闭」分支要用到。
    let effort_param = config
        .effort_param
        .as_deref()
        .unwrap_or("reasoning_effort")
        .trim()
        .to_ascii_lowercase();

    if !reasoning_enabled {
        // OpenRouter 原生 reasoning.effort 支持显式 "none"（语义：彻底关闭推理）。
        // 上游显式发 effort=none/off/disabled（或 reasoning=null）时 reasoning_enabled 为 false，
        // 直接 return 会丢失关闭意图——OpenRouter 部分模型默认开思考，不带字段无法关闭，
        // 造成行为与成本偏差；故对该形态忠实转发 {"reasoning":{"effort":"none"}}。
        // 顶层 reasoning_effort 平台的枚举不含 none，仍走上方 thinking 关闭路径、不发 effort。
        // 注意：完全不带 reasoning 字段时 reasoning_requested 返回 None 已提前 return，
        // 不会走到这里，故只有上游「显式」表达关闭才透传 none。
        if effort_param == "reasoning.effort" {
            result["reasoning"] = json!({ "effort": "none" });
        }
        return;
    }

    if !supports_effort {
        return;
    }

    let Some(effort) = body.pointer("/reasoning/effort").and_then(|v| v.as_str()) else {
        return;
    };
    let Some(mapped) = map_reasoning_effort(
        effort,
        config.effort_value_mode.as_deref(),
        config.effort_levels.as_deref(),
    ) else {
        return;
    };

    match effort_param.as_str() {
        // OpenAI 风格顶层字段（DeepSeek 官方、OpenAI o-series 等）。
        "reasoning_effort" => {
            result["reasoning_effort"] = json!(mapped);
        }
        // OpenRouter 原生归一化对象：reasoning.effort 会被 OpenRouter 翻译成各底层模型
        // （OpenAI/Grok/Gemini/Anthropic）的正确推理参数，覆盖面比顶层 OpenAI 别名更全。
        // 本转换从空对象构造、不残留原始 reasoning 对象，故不会出现 reasoning 与
        // reasoning_effort 并存触发 400 的情况（参见 openclaw#24119）。
        "reasoning.effort" => {
            result["reasoning"] = json!({ "effort": mapped });
        }
        _ => {}
    }
}

fn reasoning_requested(body: &Value) -> Option<bool> {
    if let Some(effort) = body.pointer("/reasoning/effort").and_then(|v| v.as_str()) {
        return Some(!matches!(
            effort.trim().to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled"
        ));
    }

    body.get("reasoning").map(|value| !value.is_null())
}

fn map_reasoning_effort<'a>(
    effort: &str,
    mode: Option<&str>,
    effort_levels: Option<&'a [String]>,
) -> Option<&'a str> {
    let effort = effort.trim().to_ascii_lowercase();
    if matches!(effort.as_str(), "none" | "off" | "disabled") {
        return None;
    }

    // ultra 是 Codex 扩展档位：已知枚举的专用模式（deepseek/openrouter/low_high）
    // 钳到自身最高合法档而非丢弃——丢弃会让"选最深思考"静默退化成"不带 effort"；
    // passthrough 面向枚举未知的通用上游，档位由用户/预设的 reasoningLevels 声明
    // 背书，与 max/xhigh 一样原值透传。
    match mode.unwrap_or("passthrough") {
        "deepseek" => match effort.as_str() {
            "max" | "xhigh" | "ultra" => Some("max"),
            _ => Some("high"),
        },
        "low_high" => match effort.as_str() {
            "minimal" | "low" => Some("low"),
            _ => Some("high"),
        },
        // OpenRouter effort 枚举为 xhigh|high|medium|low|minimal（无 max）。max 是
        // Codex / 部分模型的扩展档位，对 OpenRouter 非法，会触发
        // `400 reasoning_effort: Invalid option`（见 openclaw#77350）；钳到最高合法档
        // xhigh，其余合法值透传，未知值丢弃以免被上游拒绝。
        "openrouter" => match effort.as_str() {
            "max" | "xhigh" | "ultra" => Some("xhigh"),
            "high" => Some("high"),
            "medium" => Some("medium"),
            "low" => Some("low"),
            "minimal" => Some("minimal"),
            _ => None,
        },
        // OpenCode Zen：合法档位逐模型（表数据 = 供应商 modelCatalog 各条目的
        // reasoningLevels，镜像 models.dev——glm-5.2 仅 high|max、deepseek-v4-flash
        // 为 low|high|max、kimi-k3 仅 max），opencode 客户端也严格按模型声明发值，
        // 故不能用统一并集映射。无表（模型未收录目录、或为 toggle/budget 型未声明
        // effort）→ None，完全不发 reasoning_effort；有表 → 钳到「不小于请求的
        // 最近合法档」，请求超出最高档则取最高合法档；请求值本身无法识别 → None
        // （同其他模式的未知值丢弃策略）。
        "zen" => {
            let levels = effort_levels?;
            let requested = zen_effort_rank(&effort)?;
            levels
                .iter()
                .filter_map(|level| zen_effort_rank(level).map(|rank| (rank, level.as_str())))
                .filter(|(rank, _)| *rank >= requested)
                .min_by_key(|(rank, _)| *rank)
                .or_else(|| {
                    levels
                        .iter()
                        .filter_map(|level| {
                            zen_effort_rank(level).map(|rank| (rank, level.as_str()))
                        })
                        .max_by_key(|(rank, _)| *rank)
                })
                .map(|(_, level)| level)
        }
        _ => match effort.as_str() {
            "minimal" => Some("minimal"),
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some("xhigh"),
            "max" => Some("max"),
            "ultra" => Some("ultra"),
            _ => None,
        },
    }
}

/// Codex 规范档位序（minimal < low < medium < high < xhigh < max < ultra），供 zen
/// 逐模型钳制做大小比较；目录里的非法/扩展值（如 "none"）返回 None，查表时被滤掉。
fn zen_effort_rank(effort: &str) -> Option<u8> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(0),
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "xhigh" => Some(4),
        "max" => Some(5),
        "ultra" => Some(6),
        _ => None,
    }
}

/// MiniMax 严格要求 messages 中只能首条出现 `role=system`，
/// 否则返回 `invalid params, chat content has invalid message role: system (2013)`。
/// 只合并开头的指令；中途指令原地降为 user，避免改变历史时序和已缓存的前缀。
fn collapse_system_messages_to_head(messages: Vec<Value>) -> Vec<Value> {
    let mut system_chunks: Vec<String> = Vec::new();
    let mut rest: Vec<Value> = Vec::with_capacity(messages.len());

    let mut at_head = true;
    for mut msg in messages {
        if msg.get("role").and_then(|v| v.as_str()) == Some("system") {
            if !at_head {
                msg["role"] = json!("user");
                rest.push(msg);
                continue;
            }
            if let Some(text) = msg.get("content").and_then(|v| v.as_str()) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    system_chunks.push(text.to_string());
                }
                continue;
            }
        }
        at_head = false;
        rest.push(msg);
    }

    let mut out: Vec<Value> = Vec::with_capacity(rest.len() + 1);
    if !system_chunks.is_empty() {
        out.push(json!({
            "role": "system",
            "content": system_chunks.join("\n\n")
        }));
    }
    out.extend(rest);
    out
}

fn instruction_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| part.as_str())
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => other.as_str().unwrap_or_default().to_string(),
    }
}

fn append_responses_input_as_chat_messages(
    input: &Value,
    messages: &mut Vec<Value>,
    tool_context: &CodexToolContext,
) -> Result<(), ProxyError> {
    let mut pending_tool_calls = Vec::new();
    let mut pending_media = Vec::new();
    let mut pending_reasoning: Option<String> = None;
    let mut last_assistant_index: Option<usize> = None;

    match input {
        Value::String(text) => {
            messages.push(json!({
                "role": "user",
                "content": text
            }));
        }
        Value::Array(items) => {
            let mut repaired_items = items.clone();
            let repaired = synthesize_named_function_call_output_pairs(&mut repaired_items);
            if repaired > 0 {
                log::debug!(
                    "[Codex] Synthesized {repaired} standalone function call replay item(s) before Chat bridge"
                );
            }
            for item in &repaired_items {
                append_responses_item_as_chat_message(
                    item,
                    messages,
                    &mut pending_tool_calls,
                    &mut pending_media,
                    &mut pending_reasoning,
                    &mut last_assistant_index,
                    tool_context,
                )?;
            }
        }
        Value::Object(_) => {
            append_responses_item_as_chat_message(
                input,
                messages,
                &mut pending_tool_calls,
                &mut pending_media,
                &mut pending_reasoning,
                &mut last_assistant_index,
                tool_context,
            )?;
        }
        _ => {}
    }

    // If a later assistant tool-call batch was accumulated after an earlier
    // media-bearing result, the synthetic user media belongs before that next
    // assistant turn.
    flush_pending_chat_tool_media(messages, &mut pending_media);
    flush_pending_tool_calls(
        messages,
        &mut pending_tool_calls,
        &mut pending_media,
        &mut pending_reasoning,
        &mut last_assistant_index,
    );
    // 整个 input 处理完毕后仍剩余的 pending reasoning 属于「真正的尾部」思考
    // （其后已没有任何可前向附挂的 message / function_call），回溯附挂到最后一条
    // assistant；目标已有 reasoning_content 时追加，以保留同一 turn 的 embedded
    // reasoning 与 trailing reasoning。
    attach_pending_reasoning_to_previous_assistant(
        messages,
        last_assistant_index,
        &mut pending_reasoning,
    );
    merge_consecutive_assistant_messages(messages);
    backfill_tool_call_reasoning_placeholders(messages);
    Ok(())
}

fn append_responses_item_as_chat_message(
    item: &Value,
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_media: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
    tool_context: &CodexToolContext,
) -> Result<(), ProxyError> {
    let item_type = item.get("type").and_then(|v| v.as_str());
    match item_type {
        Some("function_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            pending_tool_calls.push(responses_function_call_to_chat_tool_call(
                item,
                tool_context,
            ));
        }
        Some("custom_tool_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            pending_tool_calls.push(responses_custom_tool_call_to_chat_tool_call(item));
        }
        Some("tool_search_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            pending_tool_calls.push(responses_tool_search_call_to_chat_tool_call(item));
        }
        Some("additional_tools") => {
            // Per-turn tool carrier: build_codex_tool_context_from_request already
            // consumed its tools. Do not turn role=developer carriers into empty
            // system messages for Chat Completions upstreams.
        }
        Some("function_call_output") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_media,
                pending_reasoning,
                last_assistant_index,
            );
            let call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
            let media_plan = item
                .get("output")
                .cloned()
                .and_then(plan_chat_tool_output_media);
            let output = if let Some(media_plan) = media_plan {
                queue_chat_tool_output_media(pending_media, call_id, media_plan.media_parts);
                media_plan.tool_content
            } else {
                // Cache-sensitive no-media fallback: keep these expressions
                // byte-for-byte equivalent to the pre-fix conversion.
                match item.get("output") {
                    Some(Value::String(s)) => canonicalize_json_string_if_parseable(s),
                    Some(v) => canonical_json_string(v),
                    None => String::new(),
                }
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output
            }));
        }
        Some("custom_tool_call_output") | Some("tool_search_output") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_media,
                pending_reasoning,
                last_assistant_index,
            );
            let call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
            let mut transformed_item = item.clone();
            let replacement_block = json!({
                "type": "text",
                "text": TOOL_RESULT_MEDIA_MOVED_MARKER
            });
            let mut media_parts = Vec::new();
            let replaced = transformed_item
                .get_mut("output")
                .map(|output| {
                    strip_and_clamp_media_from_tool_value(
                        output,
                        &mut media_parts,
                        ToolMediaScope::AllSupported,
                        &replacement_block,
                        TOOL_RESULT_MEDIA_MOVED_MARKER,
                    )
                })
                .unwrap_or(0);
            let output = if replaced > 0 {
                queue_chat_tool_output_media(pending_media, call_id, media_parts);
                canonical_json_string(&transformed_item)
            } else {
                // Preserve the legacy whole-item representation exactly.
                canonical_json_string(item)
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output
            }));
        }
        Some("reasoning") => {
            // reasoning 一律先进入 pending_reasoning，前向附挂到其后的
            // message / function_call（后者经 flush_pending_tool_calls 消费）。
            // 此前这里在 pending_tool_calls 为空时直接回溯附挂到上一条 assistant，
            // 会把新一轮的思考错拼进旧消息，导致紧跟的纯文本 assistant 丢失
            // reasoning_content，思考型模型（kimi 等）多轮对话因此中途"断片"。
            // 真正的尾部剩余由 input 结束时的收尾逻辑、或回合边界消息（user 等）
            // 到达时回溯附挂，见 attach_pending_reasoning_to_previous_assistant。
            append_pending_reasoning(pending_reasoning, responses_reasoning_item_text(item));
        }
        Some("input_text" | "input_image" | "input_file" | "input_audio") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_media,
                pending_reasoning,
                last_assistant_index,
            );
            // `flush_pending_tool_calls` intentionally returns early when
            // there is no new assistant batch. A previous tool result may
            // still have media waiting, so flush it before this new message.
            flush_pending_chat_tool_media(messages, pending_media);
            let role = item
                .get("role")
                .and_then(|v| v.as_str())
                .map(responses_role_to_chat_role)
                .unwrap_or("user");
            let message = json!({
                "role": role,
                "content": responses_content_to_chat_content(role, &Value::Array(vec![item.clone()]))
            });
            if role == "assistant" {
                let mut message = message;
                attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
                return Ok(());
            } else {
                // 非 assistant 的回合边界消息（user 等）：pending reasoning 不再直接
                // 丢弃，优先回溯附挂到上一条 assistant；其已有 reasoning_content 时
                // 追加尾部 reasoning。reasoning 不允许跨 user 回合泄漏到之后的
                // assistant 消息；无上一条 assistant 可附挂时自然丢弃（等同原行为）。
                attach_pending_reasoning_to_previous_assistant(
                    messages,
                    *last_assistant_index,
                    pending_reasoning,
                );
            }
            update_last_assistant_index(messages, &message, last_assistant_index);
            messages.push(message);
        }
        Some("message") | None => {
            if item.get("role").is_some() || item.get("content").is_some() {
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
                flush_pending_chat_tool_media(messages, pending_media);
                let message = responses_message_item_to_chat_message(
                    item,
                    pending_reasoning,
                    messages,
                    *last_assistant_index,
                );
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
            } else if pending_media.is_empty() {
                // Preserve legacy no-media ordering: inert message-like items
                // used to close a pending tool-call batch.
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
            }
        }
        _ => {
            if item.get("role").is_some() || item.get("content").is_some() {
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
                flush_pending_chat_tool_media(messages, pending_media);
                let message = responses_message_item_to_chat_message(
                    item,
                    pending_reasoning,
                    messages,
                    *last_assistant_index,
                );
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
            } else if pending_media.is_empty() {
                // Preserve legacy no-media ordering without letting an inert
                // unknown item flush a media-bearing result batch.
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
            }
        }
    }

    Ok(())
}

fn flush_pending_tool_calls(
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_media: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    // One Responses model turn can contain an assistant commentary message
    // directly followed by function-call items. Keep them on the same Chat
    // assistant message: a standalone text-only assistant turn teaches Chat
    // models to stop after a progress update instead of emitting the expected
    // tool call.
    if merge_pending_tool_calls_into_adjacent_assistant(
        messages,
        pending_tool_calls,
        pending_reasoning,
    ) {
        *last_assistant_index = Some(messages.len() - 1);
        return;
    }

    // Media from the preceding tool-result batch must be presented before a
    // new assistant tool-call turn. Consecutive outputs do not enter here
    // because `pending_tool_calls` is empty after the first output.
    flush_pending_chat_tool_media(messages, pending_media);
    let mut message = json!({
        "role": "assistant",
        "content": null,
        "tool_calls": std::mem::take(pending_tool_calls)
    });
    attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    *last_assistant_index = Some(messages.len());
    messages.push(message);
}

/// Merge pending Chat tool calls into a directly adjacent assistant message
/// that does not carry tool calls yet. The Responses input preserves both the
/// commentary text and the calls as separate items of the same model turn;
/// serializing them as two consecutive assistant messages lets Chat models
/// imitate the first text-only message as a complete turn.
fn merge_pending_tool_calls_into_adjacent_assistant(
    messages: &mut [Value],
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
) -> bool {
    let Some(message) = messages.last_mut() else {
        return false;
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let has_tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    if has_tool_calls {
        return false;
    }

    let Some(obj) = message.as_object_mut() else {
        return false;
    };
    obj.insert(
        "tool_calls".to_string(),
        Value::Array(std::mem::take(pending_tool_calls)),
    );
    attach_pending_reasoning_to_assistant_unique(message, pending_reasoning);
    true
}

fn attach_pending_reasoning_to_assistant_unique(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    let existing_text = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let existing_segments: Vec<&str> = existing_text
        .split("\n\n")
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    let missing_segments: Vec<&str> = reasoning
        .split("\n\n")
        .map(str::trim)
        .filter(|segment| !segment.is_empty() && !existing_segments.contains(segment))
        .collect();
    if missing_segments.is_empty() {
        return;
    }

    let merged = if existing_segments.is_empty() {
        missing_segments.join("\n\n")
    } else {
        let existing = existing_segments.join("\n\n");
        let missing = missing_segments.join("\n\n");
        format!("{existing}\n\n{missing}")
    };
    if let Some(obj) = message.as_object_mut() {
        obj.insert("reasoning_content".to_string(), Value::String(merged));
    }
}

fn responses_message_item_to_chat_message(
    item: &Value,
    pending_reasoning: &mut Option<String>,
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
) -> Value {
    let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let chat_role = responses_role_to_chat_role(role);
    let content = item
        .get("content")
        .map(|value| responses_content_to_chat_content(chat_role, value))
        .unwrap_or(Value::Null);

    let mut message = json!({
        "role": chat_role,
        "content": content
    });

    if chat_role == "assistant" {
        append_pending_reasoning(pending_reasoning, responses_message_reasoning_text(item));
        attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    } else {
        // 非 assistant 的回合边界消息（user 等）：pending reasoning 不再直接丢弃，
        // 回溯附挂到上一条 assistant；其已有 reasoning_content 时追加尾部
        // reasoning，同时防止 reasoning 跨 user 回合泄漏到之后的 assistant 消息。
        attach_pending_reasoning_to_previous_assistant(
            messages,
            last_assistant_index,
            pending_reasoning,
        );
    }

    message
}

fn responses_role_to_chat_role(role: &str) -> &'static str {
    match role {
        "system" | "developer" => "system",
        "assistant" => "assistant",
        "tool" => "tool",
        "user" | "latest_reminder" => "user",
        _ => "user",
    }
}

fn update_last_assistant_index(
    messages: &[Value],
    message: &Value,
    last_assistant_index: &mut Option<usize>,
) {
    match message.get("role").and_then(|v| v.as_str()) {
        Some("assistant") => {
            *last_assistant_index = Some(messages.len());
        }
        Some("tool") => {}
        _ => {
            *last_assistant_index = None;
        }
    }
}

fn append_pending_reasoning(pending_reasoning: &mut Option<String>, reasoning: Option<String>) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn append_unique_pending_reasoning(
    pending_reasoning: &mut Option<String>,
    reasoning: Option<String>,
) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if existing.contains(reasoning) => {}
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn attach_pending_reasoning_to_assistant(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    if reasoning.trim().is_empty() {
        return;
    }

    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, &reasoning);
    }
}

/// 在所有 input 处理完毕后，对仍缺 `reasoning_content` 的 assistant tool-call 消息补占位。
/// 必须作为管线末端的最终兜底执行：真实 reasoning 可能以尾随 `reasoning` item 的形式经
/// `attach_pending_reasoning_to_previous_assistant` 回填，过早注入占位会被
/// `append_reasoning_content` 追加而污染真实思考。
fn backfill_tool_call_reasoning_placeholders(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        let is_assistant_tool_call = message.get("role").and_then(|value| value.as_str())
            == Some("assistant")
            && message
                .get("tool_calls")
                .and_then(|value| value.as_array())
                .is_some_and(|calls| !calls.is_empty());
        if is_assistant_tool_call {
            ensure_tool_call_reasoning_content(message);
        }
    }
}

/// Codex replays one assistant turn as separate `message` + `function_call` items,
/// which the sequential converter above turns into back-to-back assistant messages
/// (text first, then a tool_calls-only message, reasoning_content duplicated on both).
/// Chat Completions allows one assistant message to carry content and tool_calls
/// together; the split shape measurably makes kimi-k3 bail out of tool loops with a
/// text-only `finish_reason: "stop"` (replay of a captured 135k-token request:
/// 6/10 split vs 0/10 merged), so merge consecutive assistants back into one.
fn merge_consecutive_assistant_messages(messages: &mut Vec<Value>) {
    let mut i = 0;
    while i + 1 < messages.len() {
        let is_pair = messages[i].get("role").and_then(Value::as_str) == Some("assistant")
            && messages[i + 1].get("role").and_then(Value::as_str) == Some("assistant");
        if !is_pair {
            i += 1;
            continue;
        }
        let next = messages.remove(i + 1);
        merge_assistant_message_into(&mut messages[i], next);
    }
}

fn merge_assistant_message_into(prev: &mut Value, next: Value) {
    let Some(prev_obj) = prev.as_object_mut() else {
        return;
    };
    let prev_content = prev_obj.remove("content");
    let merged = merge_chat_message_content(prev_content, next.get("content").cloned());
    prev_obj.insert("content".to_string(), merged);

    if let Some(mut next_calls) = next
        .get("tool_calls")
        .and_then(|value| value.as_array())
        .cloned()
    {
        if !next_calls.is_empty() {
            let entry = prev_obj
                .entry("tool_calls".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = entry.as_array_mut() {
                arr.append(&mut next_calls);
            }
        }
    }

    if let Some(next_reasoning) = next
        .get("reasoning_content")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        let is_duplicate = prev_obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_some_and(|prev| prev.trim() == next_reasoning.trim());
        if !is_duplicate {
            append_reasoning_content(prev_obj, &next_reasoning);
        }
    }
}

fn merge_chat_message_content(prev: Option<Value>, next: Option<Value>) -> Value {
    fn is_empty(value: &Value) -> bool {
        match value {
            Value::Null => true,
            Value::String(text) => text.is_empty(),
            Value::Array(parts) => parts.is_empty(),
            _ => false,
        }
    }
    match (prev, next) {
        (None, None) => Value::Null,
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (Some(a), Some(b)) => {
            if is_empty(&a) {
                return b;
            }
            if is_empty(&b) {
                return a;
            }
            match (a, b) {
                (Value::String(mut a), Value::String(b)) => {
                    a.push('\n');
                    a.push_str(&b);
                    Value::String(a)
                }
                (Value::Array(mut a), Value::Array(b)) => {
                    a.extend(b);
                    Value::Array(a)
                }
                (Value::String(a), Value::Array(mut b)) => {
                    let mut parts = vec![json!({ "type": "text", "text": a })];
                    parts.append(&mut b);
                    Value::Array(parts)
                }
                (Value::Array(mut a), Value::String(b)) => {
                    a.push(json!({ "type": "text", "text": b }));
                    Value::Array(a)
                }
                (a, _) => a,
            }
        }
    }
}

/// kimi/Moonshot、DeepSeek 等 thinking 模型要求每条带 `tool_calls` 的 assistant
/// 消息都必须携带非空 `reasoning_content`。跨轮历史恢复 miss（如代理重启丢失内存缓存、
/// call_id 歧义无法恢复、上游某轮未产出思考）时，这里补一个占位，避免上游返回
/// `reasoning_content is missing in assistant tool call message`。
/// 与 `transform::anthropic_to_openai_with_reasoning_content` 的占位行为保持对称。
fn ensure_tool_call_reasoning_content(message: &mut Value) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let has_reasoning = obj
        .get("reasoning_content")
        .and_then(|value| value.as_str())
        .is_some_and(|text| !text.trim().is_empty());
    if !has_reasoning {
        obj.insert(
            "reasoning_content".to_string(),
            Value::String("tool call".to_string()),
        );
    }
}

/// 将仍未消费的 pending reasoning 回溯附挂到上一条 assistant 消息。
///
/// 只允许两种「真正的尾部」场景调用：
/// 1. 整个 input 处理完毕后 pending_reasoning 仍有剩余——其后已没有任何可
///    前向附挂的 message / function_call；
/// 2. user 等回合边界消息到达时 pending_reasoning 非空——reasoning 不允许
///    跨 user 回合泄漏到之后的 assistant 消息，也不能直接丢弃可归属的思考。
///
/// 这里已经处于尾部/边界收尾点，不是普通 reasoning 的前向归属路径；
/// 若目标已有 reasoning_content，追加尾部 reasoning 以保留同一 assistant turn
/// 中同时出现的 embedded reasoning 与尾随 reasoning。无论是否附挂成功，
/// pending 都会被消费（拿走），绝不留到下一条 assistant。
fn attach_pending_reasoning_to_previous_assistant(
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }
    let Some(message) = last_assistant_index.and_then(|index| messages.get_mut(index)) else {
        return;
    };
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return;
    }
    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, reasoning);
    }
}

fn responses_message_reasoning_text(item: &Value) -> Option<String> {
    responses_item_reasoning_text(item)
}

fn responses_item_reasoning_text(item: &Value) -> Option<String> {
    extract_reasoning_field_text(item)
}

fn responses_reasoning_item_text(item: &Value) -> Option<String> {
    extract_reasoning_summary_text(item)
}

fn responses_content_to_chat_content(_role: &str, content: &Value) -> Value {
    if content.is_null() || content.is_string() {
        return content.clone();
    }

    let Some(parts) = content.as_array() else {
        return content.clone();
    };

    let mut chat_parts: Vec<Value> = Vec::new();
    let mut has_non_text_part = false;

    for part in parts {
        let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match part_type {
            "input_text" | "output_text" | "text" => {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "refusal" => {
                if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "input_image" => {
                if let Some(image_url) = part.get("image_url") {
                    let image_url = if image_url.is_object() {
                        image_url.clone()
                    } else {
                        json!({ "url": image_url.as_str().unwrap_or_default() })
                    };
                    chat_parts.push(json!({
                        "type": "image_url",
                        "image_url": image_url
                    }));
                    has_non_text_part = true;
                }
            }
            "input_file" => {
                if let Some(file) = responses_input_file_to_chat_file(part) {
                    chat_parts.push(json!({
                        "type": "file",
                        "file": file
                    }));
                    has_non_text_part = true;
                }
            }
            "input_audio" => {
                if let Some(input_audio) = part.get("input_audio") {
                    chat_parts.push(json!({
                        "type": "input_audio",
                        "input_audio": input_audio.clone()
                    }));
                    has_non_text_part = true;
                }
            }
            _ => {}
        }
    }

    if !has_non_text_part {
        return Value::String(
            chat_parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    Value::Array(chat_parts)
}

fn responses_input_file_to_chat_file(part: &Value) -> Option<Value> {
    chat_file_from_input_file(part)
}

/// Collect tools declared inline in the request `input` instead of top-level
/// `tools`: `tool_search_output` items (dynamically loaded tool groups) and
/// `additional_tools` carriers (Codex 0.154+ ships extra tools — the
/// `functions`/`collaboration` exec sandbox, plugins — in this Responses
/// private-extension carrier). The xAI Responses passthrough already promotes
/// the same carriers (`promote_additional_tools`); the Chat and Anthropic
/// converters go through this registry so they keep the carried tools too.
fn collect_input_declared_tools(value: &Value, context: &mut CodexToolContext) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_input_declared_tools(item, context);
            }
        }
        Value::Object(obj) => {
            if matches!(
                obj.get("type").and_then(|v| v.as_str()),
                Some("tool_search_output" | "additional_tools")
            ) {
                if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
                    for tool in tools {
                        context.add_response_tool(tool);
                    }
                }
            }
            for value in obj.values() {
                collect_input_declared_tools(value, context);
            }
        }
        _ => {}
    }
}

pub(crate) fn flatten_namespace_tool_name(namespace: &str, name: &str) -> String {
    let full_name = format!("{namespace}__{name}");
    if full_name.len() <= CHAT_TOOL_NAME_MAX_LEN {
        return full_name;
    }

    let hash = short_sha256_hex(full_name.as_bytes());
    let suffix = format!("__{hash}");
    let prefix_len = CHAT_TOOL_NAME_MAX_LEN.saturating_sub(suffix.len());
    let mut prefix = String::new();
    for ch in full_name.chars() {
        if prefix.len() + ch.len_utf8() > prefix_len {
            break;
        }
        prefix.push(ch);
    }
    format!("{prefix}{suffix}")
}

fn responses_tool_name(tool: &Value) -> Option<String> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn responses_custom_tool_description(tool: &Value) -> String {
    let mut description = String::new();
    description.push_str(CUSTOM_TOOL_PRESERVED_METADATA_HEADING);
    description.push_str("\n```json\n");
    description.push_str(&serialize_tool_definition_for_description(tool));
    description.push_str("\n```");
    description
}

fn serialize_tool_definition_for_description(tool: &Value) -> String {
    // Keep the embedded definition compact to reduce tool-description token
    // overhead for chat-only upstreams, while remaining stable across map
    // storage order.
    canonical_json_string(tool)
}

/// Normalize a function's `parameters` JSON Schema so `type` is always `"object"`.
///
/// Some Responses tools carry `parameters: null` or `parameters: {"type": null}`,
/// but OpenAI Chat Completions strictly requires `{"type": "object", "properties": {...}}`.
fn normalize_function_parameters(params: Option<&Value>) -> Value {
    let mut params = match params {
        Some(Value::Object(obj)) => Value::Object(obj.clone()),
        _ => json!({"type": "object", "properties": {}}),
    };
    if let Some(obj) = params.as_object_mut() {
        match obj.get("type").and_then(|v| v.as_str()) {
            Some("object") => {}
            _ => {
                obj.insert("type".to_string(), json!("object"));
            }
        }
    }
    params
}

fn responses_function_tool_to_chat_tool(tool: &Value, chat_name: &str) -> Option<Value> {
    if tool.get("type").and_then(|v| v.as_str()) != Some("function") {
        return None;
    }

    if let Some(function) = tool.get("function") {
        let mut chat_tool = json!({
            "type": "function",
            "function": function.clone()
        });
        if let Some(obj) = chat_tool
            .get_mut("function")
            .and_then(|value| value.as_object_mut())
        {
            // Ensure parameters.type is "object" for strict OpenAI-compatible providers
            let parameters = normalize_function_parameters(obj.get("parameters"));
            obj.insert("parameters".to_string(), parameters);

            obj.insert("name".to_string(), json!(chat_name));
            if let Some(strict) = tool.get("strict").cloned() {
                obj.entry("strict".to_string()).or_insert(strict);
            }
        }
        return Some(chat_tool);
    }

    let mut function = json!({
        "name": chat_name,
    });
    // Omit a missing description instead of serializing null — hosted tools
    // and undescribed custom tools reach this branch without the field, and
    // strict OpenAI-compatible upstreams reject the whole request on a null
    // value (400 "expected string, received null"). Same treatment as the
    // anthropic→chat/responses converters; insertion keeps the original
    // name→description→parameters key order for byte-identical output when
    // the description is present.
    if let Some(description) = tool.get("description").filter(|d| !d.is_null()) {
        function["description"] = description.clone();
    }
    function["parameters"] = normalize_function_parameters(tool.get("parameters"));
    if let Some(strict) = tool.get("strict") {
        function["strict"] = strict.clone();
    }

    Some(json!({
        "type": "function",
        "function": function
    }))
}

fn responses_function_call_to_chat_tool_call(
    item: &Value,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let namespace = item.get("namespace").and_then(|v| v.as_str());
    let chat_name = tool_context.chat_name_for_response_function(name, namespace);
    let arguments = canonicalize_tool_arguments(item.get("arguments"));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": chat_name,
            "arguments": arguments
        }
    })
}

fn responses_custom_tool_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let input = item.get("input").cloned().unwrap_or_else(|| json!(""));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": canonical_json_string(&json!({ CUSTOM_TOOL_INPUT_FIELD: input }))
        }
    })
}

fn responses_tool_search_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let arguments = item
        .get("arguments")
        .map(canonical_json_string)
        .unwrap_or_else(|| "{}".to_string());

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": TOOL_SEARCH_PROXY_NAME,
            "arguments": arguments
        }
    })
}

fn responses_tool_choice_to_chat(tool_choice: &Value, tool_context: &CodexToolContext) -> Value {
    match tool_choice {
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("function") => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let namespace = obj.get("namespace").and_then(|v| v.as_str());
            let chat_name = tool_context.chat_name_for_response_function(name, namespace);
            json!({
                "type": "function",
                "function": {
                    "name": chat_name
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("tool_search") => {
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_PROXY_NAME
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("custom") => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            json!({
                "type": "function",
                "function": {
                    "name": name
                }
            })
        }
        _ => tool_choice.clone(),
    }
}

/// Convert a non-streaming Chat Completions response into a Responses response.
#[allow(dead_code)]
pub fn chat_completion_to_response(body: Value) -> Result<Value, ProxyError> {
    chat_completion_to_response_with_context(body, &CodexToolContext::default())
}

/// Convert a non-streaming Chat Completions response into a Responses response,
/// restoring Codex-specific tool names using the original Responses request.
pub(crate) fn chat_completion_to_response_with_context(
    body: Value,
    tool_context: &CodexToolContext,
) -> Result<Value, ProxyError> {
    let choices = body
        .get("choices")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ProxyError::TransformError("No choices in chat response".to_string()))?;
    let choice = choices
        .first()
        .ok_or_else(|| ProxyError::TransformError("Empty choices in chat response".to_string()))?;
    let message = choice
        .get("message")
        .ok_or_else(|| ProxyError::TransformError("No message in chat choice".to_string()))?;

    let response_id = response_id_from_chat_id(body.get("id").and_then(|v| v.as_str()));
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let created_at = body.get("created").and_then(|v| v.as_u64()).unwrap_or(0);
    let finish_reason = choice.get("finish_reason").and_then(|v| v.as_str());

    let reasoning = chat_reasoning_text(message);
    let mut output = Vec::new();
    if let Some(reasoning_item) =
        chat_reasoning_to_response_output_item(reasoning.as_deref(), &response_id)
    {
        output.push(reasoning_item);
    }
    if let Some(message_item) = chat_message_to_response_output_item(message) {
        output.push(message_item);
    }
    let tool_calls =
        chat_tool_calls_to_response_output_items(message, reasoning.as_deref(), tool_context);

    // 丢弃过工具调用、且最终一个工具调用都没剩下时，Codex 会收到一个
    // "status=completed 但 output 里没有任何工具调用" 的回合，agent loop 必然静默
    // 收尾（#4341）。此时如实报错，而不是谎报成功。只要还剩下任何一个合法工具
    // 调用，Codex 本来就会继续，判据不成立，行为保持不变。
    //
    // 🔴 与流式分支一致，只对本应 `completed` 的回合生效：`finish_reason=length`
    // 是截断，工具调用缺 name 是截断的后果而非上游发了畸形数据，报成
    // tool_call_dropped 会给出错误的归因。
    if response_status_from_finish_reason(finish_reason) == "completed"
        && tool_calls.dropped > 0
        && tool_calls.items.is_empty()
    {
        return Err(ProxyError::TransformError(format!(
            "Upstream returned {} tool call(s) without a function name, \
             leaving no usable tool call in this turn",
            tool_calls.dropped
        )));
    }
    output.extend(tool_calls.items);

    let mut response = json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "status": response_status_from_finish_reason(finish_reason),
        "model": model,
        "output": output,
        "usage": chat_usage_to_responses_usage(body.get("usage"))
    });

    if response_status_from_finish_reason(finish_reason) == "incomplete" {
        response["incomplete_details"] = json!({ "reason": if finish_reason == Some("content_filter") { "content_filter" } else { "max_output_tokens" } });
    }

    Ok(response)
}

fn chat_reasoning_to_response_output_item(
    reasoning: Option<&str>,
    response_id: &str,
) -> Option<Value> {
    let reasoning = reasoning?;
    if reasoning.is_empty() {
        return None;
    }

    Some(json!({
        "id": format!("rs_{response_id}"),
        "type": "reasoning",
        "summary": [{
            "type": "summary_text",
            "text": reasoning
        }]
    }))
}

fn chat_reasoning_text(message: &Value) -> Option<String> {
    if let Some(reasoning) = extract_reasoning_field_text(message) {
        return Some(reasoning);
    }

    if let Some(content) = message.get("content").and_then(|v| v.as_str()) {
        if let Some((reasoning, _answer)) = split_leading_think_block(content) {
            if !reasoning.is_empty() {
                return Some(reasoning);
            }
        }
    }

    None
}

fn chat_message_to_response_output_item(message: &Value) -> Option<Value> {
    let mut content = Vec::new();

    if let Some(text) = message.get("content").and_then(|v| v.as_str()) {
        let text = split_leading_think_block(text)
            .map(|(_reasoning, answer)| answer)
            .unwrap_or_else(|| text.to_string());
        if !text.is_empty() {
            content.push(json!({
                "type": "output_text",
                "text": text,
                "annotations": []
            }));
        }
    } else if let Some(parts) = message.get("content").and_then(|v| v.as_array()) {
        for part in parts {
            let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match part_type {
                "text" | "output_text" => {
                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "output_text",
                                "text": text,
                                "annotations": []
                            }));
                        }
                    }
                }
                "refusal" => {
                    if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "refusal",
                                "refusal": text
                            }));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(refusal) = message.get("refusal").and_then(|v| v.as_str()) {
        if !refusal.is_empty() {
            content.push(json!({
                "type": "refusal",
                "refusal": refusal
            }));
        }
    }

    if content.is_empty() {
        return None;
    }

    Some(json!({
        "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": content
    }))
}

/// 非流式工具调用转换结果。`dropped` 记录因缺少合法函数名而被丢弃的条数，
/// 供调用方判断本回合是否已经不可能让 Codex 继续（见 #4341）。
struct ChatToolCallItems {
    items: Vec<Value>,
    dropped: usize,
}

fn chat_tool_calls_to_response_output_items(
    message: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> ChatToolCallItems {
    let mut output = Vec::new();
    let mut dropped = 0usize;

    if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for (index, tool_call) in tool_calls.iter().enumerate() {
            // Skip tool calls with missing function names (defensive: some models
            // may generate tool calls without providing a valid name)
            let function = tool_call.get("function").unwrap_or(&Value::Null);
            let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
            // 纯空白名同样对应不到任何已发布工具，与空名同等对待。
            if name.trim().is_empty() {
                dropped += 1;
                // 只记结构信息，不记 arguments 内容（可能包含用户代码）。
                let call_id_empty = tool_call
                    .get("id")
                    .and_then(|v| v.as_str())
                    .is_none_or(str::is_empty);
                let args_bytes = function
                    .get("arguments")
                    .and_then(|v| v.as_str())
                    .map(str::len)
                    .unwrap_or(0);
                log::warn!(
                    "[Codex] dropped tool call: index={index} call_id_empty={call_id_empty} \
                     args_bytes={args_bytes} tools_total={}",
                    tool_calls.len()
                );
                continue;
            }
            output.push(chat_tool_call_to_response_item(
                tool_call,
                index,
                reasoning,
                tool_context,
            ));
        }
    } else if let Some(function_call) = message.get("function_call") {
        match chat_legacy_function_call_to_response_item(function_call, reasoning, tool_context) {
            Some(item) => output.push(item),
            None => dropped += 1,
        }
    }

    ChatToolCallItems {
        items: output,
        dropped,
    }
}

fn chat_tool_call_to_response_item(
    tool_call: &Value,
    index: usize,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let function = tool_call.get("function").unwrap_or(&Value::Null);
    let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = if tool_context.is_custom_tool_chat_name(name)
        && function
            .get("arguments")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().is_empty())
    {
        String::new()
    } else {
        canonicalize_tool_arguments(function.get("arguments"))
    };

    let item_id = response_tool_call_item_id_from_chat_name(&call_id, name, tool_context);
    response_tool_call_item_from_chat_name(
        &item_id,
        "completed",
        &call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    )
}

fn chat_legacy_function_call_to_response_item(
    function_call: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Option<Value> {
    let call_id = function_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("call_0");
    let name = function_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Skip legacy function calls with missing names (defensive: some models
    // may generate function_call without providing a valid name)。
    // 纯空白名同样对应不到任何已发布工具，与空名同等对待。
    if name.trim().is_empty() {
        // 只记结构信息，不记 arguments 内容（可能包含用户代码）。
        let args_bytes = function_call
            .get("arguments")
            .and_then(|v| v.as_str())
            .map(str::len)
            .unwrap_or(0);
        log::warn!(
            "[Codex] dropped legacy function_call: call_id={call_id} args_bytes={args_bytes}"
        );
        return None;
    }

    let arguments = if tool_context.is_custom_tool_chat_name(name)
        && function_call
            .get("arguments")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().is_empty())
    {
        String::new()
    } else {
        canonicalize_tool_arguments(function_call.get("arguments"))
    };

    let item_id = response_tool_call_item_id_from_chat_name(call_id, name, tool_context);
    Some(response_tool_call_item_from_chat_name(
        &item_id,
        "completed",
        call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    ))
}

pub(crate) fn response_tool_call_item_id_from_chat_name(
    call_id: &str,
    chat_name: &str,
    tool_context: &CodexToolContext,
) -> String {
    if tool_context.is_tool_search_chat_name(chat_name) {
        responses_item_id_from_call_id("tsc_", call_id)
    } else if tool_context.is_custom_tool_chat_name(chat_name) {
        responses_item_id_from_call_id("ctc_", call_id)
    } else {
        responses_item_id_from_call_id("fc_", call_id)
    }
}

/// Stamp a Responses item id from an upstream chat call_id at bridge entry.
/// Upstream tool_call ids are not trustworthy: serving stacks have been
/// observed leaking non-ASCII model output into the id slot. Keep the
/// readable form when the complete item ID is canonical, including its
/// prefix; otherwise use the existing hashed form before Codex records it.
fn responses_item_id_from_call_id(prefix: &str, call_id: &str) -> String {
    let item_id = format!("{prefix}{call_id}");
    if !call_id.is_empty() && is_canonical_responses_item_id(&item_id) {
        item_id
    } else {
        normalized_responses_item_id(prefix, call_id)
    }
}

pub(crate) fn response_tool_call_item_from_chat_name(
    item_id: &str,
    status: &str,
    call_id: &str,
    chat_name: &str,
    arguments: &str,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    match tool_context.lookup_chat_name(chat_name) {
        Some(spec) if spec.kind == CodexToolKind::ToolSearch => {
            response_tool_search_call_item(call_id, status, arguments, reasoning)
        }
        Some(spec) if spec.kind == CodexToolKind::Custom => response_custom_tool_call_item(
            item_id, status, call_id, &spec.name, arguments, reasoning,
        ),
        Some(spec) => response_function_call_item_with_namespace(
            item_id,
            status,
            call_id,
            &spec.name,
            spec.namespace.as_deref(),
            arguments,
            reasoning,
        ),
        None => {
            response_function_call_item(item_id, status, call_id, chat_name, arguments, reasoning)
        }
    }
}

fn response_tool_search_call_item(
    call_id: &str,
    status: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let parsed_arguments = parse_tool_arguments_object(arguments);
    let mut item = json!({
        "id": responses_item_id_from_call_id("tsc_", call_id),
        "type": "tool_search_call",
        "call_id": call_id,
        "status": status,
        "execution": "client",
        "arguments": parsed_arguments
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn response_custom_tool_call_item(
    item_id: &str,
    status: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let input = custom_tool_input_from_chat_arguments(arguments);
    let mut item = json!({
        "id": item_id,
        "type": "custom_tool_call",
        "status": status,
        "call_id": call_id,
        "name": name,
        "input": input
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn parse_tool_arguments_object(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({ "query": arguments }))
}

pub(crate) fn custom_tool_input_from_chat_arguments(arguments: &str) -> String {
    if arguments.trim().is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(obj)) => obj
            .get(CUSTOM_TOOL_INPUT_FIELD)
            .and_then(|value| value.as_str())
            .unwrap_or(arguments)
            .to_string(),
        _ => arguments.to_string(),
    }
}

pub(crate) fn chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage.filter(|value| value.is_object() && !value.is_null()) else {
        return json!({
            "input_tokens": 0,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens": 0,
            "total_tokens": 0,
            "output_tokens_details": { "reasoning_tokens": 0 }
        });
    };

    let input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(input_tokens + output_tokens);

    let mut result = json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens
    });

    let direct_cache_read = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cached = direct_cache_read
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            usage
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        // DeepSeek Chat 的文档化缓存命中字段（与 usage/parser.rs 的处理对应），末位兜底。
        // 官方端点目前把同值镜像进未文档化的 prompt_tokens_details.cached_tokens（上面的
        // 标准字段已命中），故仅当上游只发文档字段、不发镜像时此兜底生效（如部分中转），
        // 并防御未文档化镜像将来消失；上游发任一标准字段时行为零变化。
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let cache_write = usage
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cache_write_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    if cached > 0 || cache_write > 0 {
        result["input_tokens_details"] = json!({
            "cached_tokens": cached,
            "cache_write_tokens": cache_write
        });
    } else {
        result["input_tokens_details"] = json!({ "cached_tokens": 0 });
    }

    if let Some(details) = usage
        .get("completion_tokens_details")
        .filter(|v| v.is_object())
    {
        let mut details = details.clone();
        if details.get("reasoning_tokens").is_none() {
            details["reasoning_tokens"] = json!(0);
        }
        result["output_tokens_details"] = details;
    } else {
        result["output_tokens_details"] = json!({ "reasoning_tokens": 0 });
    }

    if let Some(cache_read) = direct_cache_read {
        result["cache_read_input_tokens"] = json!(cache_read);
    }
    if cache_write > 0 {
        result["cache_creation_input_tokens"] = json!(cache_write);
    }

    result
}

pub(crate) fn response_id_from_chat_id(id: Option<&str>) -> String {
    let id = id.filter(|id| !id.trim().is_empty()).unwrap_or("ccswitch");
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

pub(crate) fn response_status_from_finish_reason(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length" | "content_filter") => "incomplete",
        _ => "completed",
    }
}

/// 把 Chat Completions 上游的错误体规整成 OpenAI Responses API 风格的错误对象。
///
/// 兼容三类输入：
/// 1. 标准 OpenAI 形式 `{"error": {"message": "...", "type": "...", "code": ...}}`
/// 2. MiniMax 等非标形式（如 `{"base_resp": {"status_code": 2013, "status_msg": "..."}}`）
/// 3. 顶层只有 `message` / `detail` / 裸字符串的最小错误
///
/// 输出统一为 `{"error": {"message", "type", "code", "param"}}`，与 OpenAI Responses
/// API 错误响应一致；Codex 客户端的错误处理只识别这个形状。
pub fn chat_error_to_response_error(body: Option<&Value>) -> Value {
    let Some(value) = body else {
        return json!({
            "error": {
                "message": "Upstream returned an empty error response",
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    };

    if let Some(text) = value.as_str() {
        return json!({
            "error": {
                "message": text,
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    }

    let source = value.get("error").unwrap_or(value);

    let message = source
        .get("message")
        .or_else(|| source.get("detail"))
        .or_else(|| source.get("status_msg"))
        .or_else(|| source.pointer("/base_resp/status_msg"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| source.as_str().map(ToString::to_string))
        .unwrap_or_else(|| {
            // 没法从字段提取出文本，就把整个 JSON 序列化回去，方便用户排查。
            serde_json::to_string(source).unwrap_or_else(|_| "Upstream error".to_string())
        });

    let error_type = source
        .get("type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| "upstream_error".to_string());

    let code = source
        .get("code")
        .cloned()
        .or_else(|| source.pointer("/base_resp/status_code").cloned())
        .unwrap_or(serde_json::Value::Null);

    let param = source
        .get("param")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    json!({
        "error": {
            "message": message,
            "type": error_type,
            "code": code,
            "param": param,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    const CODEX_LOCAL_COMPACTION_HANDOFF_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";

    fn large_test_image_data_url() -> String {
        let bytes = b"CC_SWITCH_TOOL_MEDIA_SENTINEL".repeat(400);
        format!("data:image/png;base64,{}", STANDARD.encode(bytes))
    }

    fn message_roles(result: &Value) -> Vec<&str> {
        result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect()
    }

    fn test_function_call(call_id: &str) -> Value {
        json!({
            "type": "function_call",
            "call_id": call_id,
            "name": "view_image",
            "arguments": "{}"
        })
    }

    fn test_function_output(call_id: &str, output: Value) -> Value {
        json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        })
    }

    fn convert_test_input(items: Vec<Value>) -> Value {
        responses_to_chat_completions(json!({
            "model": "kimi-k3",
            "input": items
        }))
        .unwrap()
    }

    fn result_messages(result: &Value) -> &[Value] {
        result["messages"].as_array().unwrap()
    }

    fn codex_local_handoff_text(summary: &str) -> String {
        format!("{CODEX_LOCAL_COMPACTION_HANDOFF_PREFIX}\n{summary}")
    }

    #[test]
    fn responses_upstream_normalizes_noncanonical_replayed_item_ids() {
        let additional_tools_id = "msg_vendor_additional_tools";
        let message_id = "resp_chatcmpl-52be6db9-2144-9f90-b09a-9802ddf11929_msg";
        let agent_message_id = "msg_vendor_agent_message";
        let local_shell_id = "call_vendor_local_shell";
        let function_id = "call_vendor_function";
        let function_output_id = "msg_vendor_function_output";
        let custom_id = "call_vendor_custom";
        let custom_output_id = "msg_vendor_custom_output";
        let tool_search_id = "msg_vendor_tool_search";
        let tool_search_output_id = "msg_vendor_tool_search_output";
        let web_search_id = "call_vendor_web_search";
        let image_generation_id = "msg_vendor_image_generation";
        let compaction_id = "msg_vendor_compaction";
        let context_compaction_id = "msg_vendor_context_compaction";
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [
                {
                    "id": additional_tools_id,
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": []
                },
                {
                    "id": message_id,
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "done"}]
                },
                {
                    "id": agent_message_id,
                    "type": "agent_message",
                    "author": "assistant",
                    "recipient": "user",
                    "content": [{"type": "input_text", "text": "agent done"}]
                },
                {
                    "id": local_shell_id,
                    "type": "local_shell_call",
                    "call_id": "call_shell",
                    "status": "completed",
                    "action": {"type": "exec", "command": ["echo", "ok"]}
                },
                {
                    "id": function_id,
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{}"
                },
                {
                    "id": function_output_id,
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "file contents"
                },
                {
                    "id": custom_id,
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_2",
                    "name": "apply_patch",
                    "input": "*** Begin Patch"
                },
                {
                    "id": custom_output_id,
                    "type": "custom_tool_call_output",
                    "call_id": "call_2",
                    "output": "Done!"
                },
                {
                    "id": tool_search_id,
                    "type": "tool_search_call",
                    "call_id": "call_3",
                    "status": "completed",
                    "execution": "client",
                    "arguments": {"query": "browser"}
                },
                {
                    "id": tool_search_output_id,
                    "type": "tool_search_output",
                    "call_id": "call_3",
                    "status": "completed",
                    "execution": "client",
                    "tools": [{"name": "browser"}]
                },
                {
                    "id": web_search_id,
                    "type": "web_search_call",
                    "status": "completed"
                },
                {
                    "id": image_generation_id,
                    "type": "image_generation_call",
                    "status": "completed",
                    "result": "Zm9v"
                },
                {
                    "id": compaction_id,
                    "type": "compaction",
                    "encrypted_content": "encrypted-summary"
                },
                {
                    "id": context_compaction_id,
                    "type": "context_compaction",
                    "encrypted_content": "encrypted-context"
                }
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            14
        );
        assert_eq!(
            body["input"][0]["id"],
            format!(
                "at_ccswitch_{}",
                short_sha256_hex(additional_tools_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][1]["id"],
            format!("msg_ccswitch_{}", short_sha256_hex(message_id.as_bytes()))
        );
        assert_eq!(
            body["input"][2]["id"],
            format!(
                "amsg_ccswitch_{}",
                short_sha256_hex(agent_message_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][3]["id"],
            format!(
                "lsh_ccswitch_{}",
                short_sha256_hex(local_shell_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][4]["id"],
            format!("fc_ccswitch_{}", short_sha256_hex(function_id.as_bytes()))
        );
        assert_eq!(
            body["input"][5]["id"],
            format!(
                "fco_ccswitch_{}",
                short_sha256_hex(function_output_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][6]["id"],
            format!("ctc_ccswitch_{}", short_sha256_hex(custom_id.as_bytes()))
        );
        assert_eq!(
            body["input"][7]["id"],
            format!(
                "ctco_ccswitch_{}",
                short_sha256_hex(custom_output_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][8]["id"],
            format!(
                "tsc_ccswitch_{}",
                short_sha256_hex(tool_search_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][9]["id"],
            format!(
                "tso_ccswitch_{}",
                short_sha256_hex(tool_search_output_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][10]["id"],
            format!("ws_ccswitch_{}", short_sha256_hex(web_search_id.as_bytes()))
        );
        assert_eq!(
            body["input"][11]["id"],
            format!(
                "ig_ccswitch_{}",
                short_sha256_hex(image_generation_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][12]["id"],
            format!(
                "cmp_ccswitch_{}",
                short_sha256_hex(compaction_id.as_bytes())
            )
        );
        assert_eq!(
            body["input"][13]["id"],
            format!(
                "cmp_ccswitch_{}",
                short_sha256_hex(context_compaction_id.as_bytes())
            )
        );
        assert_eq!(body["input"][3]["call_id"], "call_shell");
        assert_eq!(body["input"][3]["action"]["type"], "exec");
        assert_eq!(body["input"][4]["call_id"], "call_1");
        assert_eq!(body["input"][5]["call_id"], "call_1");
        assert_eq!(body["input"][5]["output"], "file contents");
        assert_eq!(body["input"][6]["call_id"], "call_2");
        assert_eq!(body["input"][7]["call_id"], "call_2");
        assert_eq!(body["input"][7]["output"], "Done!");
        assert_eq!(body["input"][8]["call_id"], "call_3");
        assert_eq!(body["input"][9]["call_id"], "call_3");
        assert_eq!(body["input"][9]["tools"][0]["name"], "browser");
        assert_eq!(body["input"][11]["result"], "Zm9v");
        assert_eq!(body["input"][12]["encrypted_content"], "encrypted-summary");
        assert_eq!(body["input"][13]["encrypted_content"], "encrypted-context");
    }

    #[test]
    fn responses_upstream_keeps_canonical_replayed_item_ids() {
        let mut body = json!({
            "input": [
                {"id": "at_1", "type": "additional_tools"},
                {"id": "msg_1", "type": "message"},
                {"id": "amsg_1", "type": "agent_message"},
                {"id": "lsh_1", "type": "local_shell_call"},
                {"id": "fc_1", "type": "function_call"},
                {"id": "fco_1", "type": "function_call_output"},
                {"id": "ctc_1", "type": "custom_tool_call"},
                {"id": "ctco_1", "type": "custom_tool_call_output"},
                {"id": "tsc_1", "type": "tool_search_call"},
                {"id": "tso_1", "type": "tool_search_output"},
                {"id": "ws_1", "type": "web_search_call"},
                {"id": "ig_1", "type": "image_generation_call"},
                {"id": "cmp_1", "type": "compaction"},
                {"id": "cmp_2", "type": "context_compaction"}
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            0
        );
        assert_eq!(body["input"][0]["id"], "at_1");
        assert_eq!(body["input"][1]["id"], "msg_1");
        assert_eq!(body["input"][2]["id"], "amsg_1");
        assert_eq!(body["input"][3]["id"], "lsh_1");
        assert_eq!(body["input"][4]["id"], "fc_1");
        assert_eq!(body["input"][5]["id"], "fco_1");
        assert_eq!(body["input"][6]["id"], "ctc_1");
        assert_eq!(body["input"][7]["id"], "ctco_1");
        assert_eq!(body["input"][8]["id"], "tsc_1");
        assert_eq!(body["input"][9]["id"], "tso_1");
        assert_eq!(body["input"][10]["id"], "ws_1");
        assert_eq!(body["input"][11]["id"], "ig_1");
        assert_eq!(body["input"][12]["id"], "cmp_1");
        assert_eq!(body["input"][13]["id"], "cmp_2");
    }

    #[test]
    fn responses_upstream_synthesizes_pair_for_delegation_output_without_call_id() {
        let orphan_id = "fco_01a06d0e-8951-7b63-9df9-51d972092286";
        let mut body = json!({
            "input": [
                {
                    "type": "function_call_output",
                    "id": orphan_id,
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "<codex_delegation><input>do it</input></codex_delegation>"
                }
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            2
        );
        assert_eq!(body["input"][0]["type"], "function_call");
        assert_eq!(body["input"][0]["name"], "send_message_to_thread");
        assert_eq!(body["input"][0]["namespace"], "codex_app");
        assert_eq!(body["input"][0]["arguments"], "{}");
        assert_eq!(
            body["input"][0]["call_id"],
            format!("call_ccswitch_{}", short_sha256_hex(orphan_id.as_bytes()))
        );
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["call_id"], body["input"][0]["call_id"]);
        assert_eq!(
            body["input"][1]["output"],
            "<codex_delegation><input>do it</input></codex_delegation>"
        );
    }

    #[test]
    fn responses_upstream_synthesizes_pair_for_automation_output_without_call_id() {
        let orphan_id = "fco_automation_update";
        let mut body = json!({
            "input": [
                {
                    "type": "function_call_output",
                    "id": orphan_id,
                    "name": "automation_update",
                    "namespace": "codex_app",
                    "output": "Automation: 每日投资策略"
                }
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            2
        );
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["input"][0]["type"], "function_call");
        assert_eq!(body["input"][0]["name"], "automation_update");
        assert_eq!(body["input"][0]["namespace"], "codex_app");
        assert_eq!(body["input"][0]["arguments"], "{}");
        assert_eq!(
            body["input"][0]["call_id"],
            format!("call_ccswitch_{}", short_sha256_hex(orphan_id.as_bytes()))
        );
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["call_id"], body["input"][0]["call_id"]);
        assert_eq!(body["input"][1]["output"], "Automation: 每日投资策略");
    }

    #[test]
    fn responses_upstream_synthesizes_pair_for_plain_codex_app_output() {
        let mut body = json!({
            "input": [
                {
                    "type": "function_call_output",
                    "id": "fco_plain",
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "plain tool result"
                }
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            2
        );
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["input"][0]["type"], "function_call");
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["call_id"], body["input"][0]["call_id"]);
    }

    #[test]
    fn named_pair_synthesis_keeps_existing_pair() {
        let mut input = vec![
            json!({
                "type": "function_call",
                "id": "fc_existing",
                "call_id": "call_existing",
                "name": "automation_update",
                "namespace": "codex_app",
                "arguments": "{}"
            }),
            json!({
                "type": "function_call_output",
                "id": "fco_existing",
                "call_id": "call_existing",
                "name": "automation_update",
                "namespace": "codex_app",
                "output": "Automation: 每日投资策略"
            }),
        ];
        let original = input.clone();

        assert_eq!(synthesize_named_function_call_output_pairs(&mut input), 0);
        assert_eq!(input, original);
    }

    #[test]
    fn named_pair_synthesis_reuses_unpaired_existing_call_id() {
        let mut input = vec![json!({
            "type": "function_call_output",
            "id": "fco_existing_call_id",
            "call_id": "call_existing",
            "name": "automation_update",
            "namespace": "codex_app",
            "output": "Automation: 每日投资策略"
        })];

        assert_eq!(synthesize_named_function_call_output_pairs(&mut input), 1);
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "function_call");
        assert_eq!(input[0]["call_id"], "call_existing");
        assert_eq!(input[1]["call_id"], "call_existing");
    }

    #[test]
    fn named_pair_synthesis_is_deterministic_and_idempotent() {
        let mut first = vec![json!({
            "type": "function_call_output",
            "name": "automation_update",
            "namespace": "codex_app",
            "output": "Automation: 每日投资策略"
        })];
        let mut second = first.clone();

        assert_eq!(synthesize_named_function_call_output_pairs(&mut first), 2);
        assert_eq!(synthesize_named_function_call_output_pairs(&mut second), 2);
        assert_eq!(first, second);

        let repaired = first.clone();
        assert_eq!(synthesize_named_function_call_output_pairs(&mut first), 0);
        assert_eq!(first, repaired);
    }

    #[test]
    fn named_pair_synthesis_supports_open_and_optional_namespaces() {
        let mut input = vec![
            json!({
                "type": "function_call_output",
                "id": "fco_codex_tui",
                "name": "send_message_to_thread",
                "namespace": "codex_tui",
                "output": "tui result"
            }),
            json!({
                "type": "function_call_output",
                "id": "fco_slack",
                "name": "notifications",
                "namespace": "slack",
                "output": "slack result"
            }),
            json!({
                "type": "function_call_output",
                "id": "fco_no_namespace",
                "name": "local_tool",
                "output": "local result"
            }),
        ];

        assert_eq!(synthesize_named_function_call_output_pairs(&mut input), 6);
        assert_eq!(input.len(), 6);
        assert_eq!(input[0]["namespace"], "codex_tui");
        assert_eq!(input[1]["call_id"], input[0]["call_id"]);
        assert_eq!(input[2]["namespace"], "slack");
        assert_eq!(input[3]["call_id"], input[2]["call_id"]);
        assert!(input[4].get("namespace").is_none());
        assert_eq!(input[5]["call_id"], input[4]["call_id"]);
    }

    #[test]
    fn named_pair_synthesis_ignores_missing_or_blank_names() {
        let mut input = vec![
            json!({
                "type": "function_call_output",
                "id": "fco_missing_name",
                "namespace": "codex_app",
                "output": "result"
            }),
            json!({
                "type": "function_call_output",
                "id": "fco_blank_name",
                "name": "   ",
                "namespace": "codex_app",
                "output": "result"
            }),
        ];
        let original = input.clone();

        assert_eq!(synthesize_named_function_call_output_pairs(&mut input), 0);
        assert_eq!(input, original);
    }

    #[test]
    fn responses_upstream_normalizes_message_id_used_by_web_search_call() {
        let source_id = "msg_ddd6f038-4842-48ae-8764-1dd35de686c4";
        let mut body = json!({
            "model": "gpt-5.5",
            "input": [{
                "id": source_id,
                "type": "web_search_call",
                "status": "completed"
            }]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            1
        );
        assert_eq!(
            body["input"][0]["id"],
            format!("ws_ccswitch_{}", short_sha256_hex(source_id.as_bytes()))
        );
    }

    #[test]
    fn response_output_normalizes_third_party_native_responses_item_ids() {
        let message_id = "resp_vendor_msg";
        let reasoning_id = "vendor_reasoning";
        let function_id = "call_vendor_function";
        let encrypted_reasoning_id = "vendor_encrypted";
        let mut body = json!({
            "id": "resp_vendor",
            "object": "response",
            "output": [
                {
                    "id": message_id,
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}]
                },
                {
                    "id": reasoning_id,
                    "type": "reasoning",
                    "status": "completed",
                    "summary": [{"type": "summary_text", "text": "thinking"}]
                },
                {
                    "id": function_id,
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{}"
                },
                {
                    "id": encrypted_reasoning_id,
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": "opaque-provider-bound-payload"
                }
            ]
        });

        assert_eq!(normalize_response_output_item_ids(&mut body), 3);
        assert_eq!(
            body["output"][0]["id"],
            format!("msg_ccswitch_{}", short_sha256_hex(message_id.as_bytes()))
        );
        assert_eq!(
            body["output"][1]["id"],
            format!("rs_ccswitch_{}", short_sha256_hex(reasoning_id.as_bytes()))
        );
        assert_eq!(body["output"][1]["status"], "completed");
        assert_eq!(
            body["output"][2]["id"],
            format!("fc_ccswitch_{}", short_sha256_hex(function_id.as_bytes()))
        );
        assert_eq!(body["output"][3]["id"], encrypted_reasoning_id);
        assert_eq!(
            body["output"][3]["encrypted_content"],
            "opaque-provider-bound-payload"
        );
    }

    #[tokio::test]
    async fn response_output_normalize_sse_rewrites_item_id_references() {
        use futures::{stream, StreamExt};

        let source_id = "resp_vendor_msg";
        let input = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(format!(
            "event: response.output_item.added\n\
             data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"{source_id}\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
             event: response.output_text.delta\n\
             data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"{source_id}\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi\"}}\n\n"
        )))]);
        let out = create_response_output_id_normalize_sse_stream(input)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .map(|bytes| String::from_utf8(bytes.to_vec()).unwrap())
            .collect::<String>();
        let normalized = format!("msg_ccswitch_{}", short_sha256_hex(source_id.as_bytes()));

        assert!(out.contains(&format!("\"id\":\"{normalized}\"")));
        assert!(out.contains(&format!("\"item_id\":\"{normalized}\"")));
        assert!(!out.contains(source_id));
    }

    #[tokio::test]
    async fn response_output_normalize_sse_rewrites_nested_completed_output() {
        use futures::{stream, StreamExt};

        let source_id = "resp_vendor_msg";
        let input = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(format!(
            "event: response.completed\n\
             data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"output\":[{{\"id\":\"{source_id}\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"done\"}}]}}]}}}}\n\n"
        )))]);
        let out = create_response_output_id_normalize_sse_stream(input)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .map(|bytes| String::from_utf8(bytes.to_vec()).unwrap())
            .collect::<String>();
        let normalized = format!("msg_ccswitch_{}", short_sha256_hex(source_id.as_bytes()));

        assert!(out.contains(&format!("\"id\":\"{normalized}\"")));
        assert!(!out.contains(source_id));
    }

    #[tokio::test]
    async fn response_output_normalize_sse_converts_upstream_error_to_response_failed() {
        use futures::{stream, StreamExt};

        let input = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(
            "event: error\n:HTTP_STATUS/400\ndata: {\"code\":\"InvalidParameter\",\"message\":\"message[0]: id must start with msg_\"}\n\n",
        ))]);
        let out = create_response_output_id_normalize_sse_stream(input)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .map(|bytes| String::from_utf8(bytes.to_vec()).unwrap())
            .collect::<String>();

        assert!(out.contains("event: response.failed"));
        assert!(out.contains("InvalidParameter"));
        assert!(out.contains("message[0]: id must start with msg_"));
        assert!(out.contains("invalid_request_error"));
        assert!(!out.contains("event: error"));
    }

    #[test]
    fn responses_upstream_preserves_canonical_plain_reasoning_status_and_summary() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [{
                "id": "rs_resp_chatcmpl-b4d3bcf7f34003ac",
                "type": "reasoning",
                "status": "completed",
                "summary": [{
                    "type": "summary_text",
                    "text": "plain third-party reasoning"
                }]
            }]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            0
        );
        assert_eq!(body["input"][0]["id"], "rs_resp_chatcmpl-b4d3bcf7f34003ac");
        assert_eq!(body["input"][0]["status"], "completed");
        assert_eq!(
            body["input"][0]["summary"][0]["text"],
            "plain third-party reasoning"
        );
    }

    #[test]
    fn responses_upstream_normalizes_noncanonical_plain_reasoning_without_dropping_fields() {
        let mut body = json!({
            "input": [{
                "id": "vendor_reasoning",
                "type": "reasoning",
                "status": "completed",
                "summary": [{
                    "type": "summary_text",
                    "text": "third-party reasoning"
                }]
            }]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            1
        );
        assert_eq!(
            body["input"][0]["id"],
            format!(
                "rs_ccswitch_{}",
                short_sha256_hex("vendor_reasoning".as_bytes())
            )
        );
        assert_eq!(body["input"][0]["status"], "completed");
        assert_eq!(
            body["input"][0]["summary"][0]["text"],
            "third-party reasoning"
        );
    }

    #[test]
    fn official_responses_upstream_strips_plain_reasoning_identity_without_dropping_summary() {
        let mut body = json!({
            "input": [{
                "id": "msg_d54d69c1-79ad-4c26-ab28-a07e7e7b5e83",
                "type": "reasoning",
                "status": "completed",
                "summary": [{
                    "type": "summary_text",
                    "text": "third-party reasoning"
                }]
            }]
        });

        assert_eq!(
            normalize_official_replayed_item_ids_for_responses_upstream(&mut body),
            1
        );
        assert!(body["input"][0].get("id").is_none());
        assert!(body["input"][0].get("status").is_none());
        assert_eq!(
            body["input"][0]["summary"][0]["text"],
            "third-party reasoning"
        );
    }

    #[test]
    fn official_responses_upstream_clears_foreign_plaintext_reasoning_content() {
        let mut body = json!({
            "input": [
                {
                    "id": "rs_ccswitch_93dec832ac7bd8aa",
                    "type": "reasoning",
                    "summary": [],
                    "content": [{"type": "reasoning_text", "text": "third-party reasoning"}],
                    "encrypted_content": null
                },
                {
                    "id": "rs_official",
                    "type": "reasoning",
                    "content": [],
                    "encrypted_content": "official-ciphertext"
                }
            ]
        });

        assert_eq!(
            normalize_official_replayed_item_ids_for_responses_upstream(&mut body),
            1
        );
        assert!(body["input"][0].get("id").is_none());
        assert!(body["input"][0]["content"].is_null());
        assert!(body["input"][0]["encrypted_content"].is_null());
        assert_eq!(body["input"][1]["id"], "rs_official");
        assert_eq!(body["input"][1]["content"], json!([]));
        assert_eq!(body["input"][1]["encrypted_content"], "official-ciphertext");
    }

    #[test]
    fn official_responses_upstream_still_normalizes_non_reasoning_item_ids() {
        let source_id = "msg_ddd6f038-4842-48ae-8764-1dd35de686c4";
        let mut body = json!({
            "input": [{
                "id": source_id,
                "type": "web_search_call",
                "status": "completed"
            }]
        });

        assert_eq!(
            normalize_official_replayed_item_ids_for_responses_upstream(&mut body),
            1
        );
        assert_eq!(
            body["input"][0]["id"],
            format!("ws_ccswitch_{}", short_sha256_hex(source_id.as_bytes()))
        );
    }

    #[test]
    fn official_responses_upstream_preserves_named_standalone_function_output() {
        let mut body = json!({
            "input": [{
                "id": "fco_automation_update",
                "type": "function_call_output",
                "name": "automation_update",
                "namespace": "codex_app",
                "output": "Automation: 每日投资策略"
            }]
        });
        let original = body.clone();

        assert_eq!(
            normalize_official_replayed_item_ids_for_responses_upstream(&mut body),
            0
        );
        assert_eq!(body, original);
    }

    #[test]
    fn responses_upstream_assigns_unique_ids_to_empty_or_missing_replay_ids() {
        let mut body = json!({
            "input": [
                {
                    "id": "",
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "same"}]
                },
                {
                    "id": "",
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "same"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "reply"}]
                }
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            3
        );
        let first = body["input"][0]["id"].as_str().unwrap();
        let second = body["input"][1]["id"].as_str().unwrap();
        let third = body["input"][2]["id"].as_str().unwrap();
        assert!(first.starts_with("msg_ccswitch_"));
        assert!(second.starts_with("msg_ccswitch_"));
        assert!(third.starts_with("msg_ccswitch_"));
        assert_ne!(first, second);
        assert_ne!(first, third);
        assert_ne!(second, third);
    }

    #[test]
    fn openai_request_keeps_encrypted_reasoning_identity() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [{
                "id": "vendor_encrypted_reasoning",
                "type": "reasoning",
                "status": "completed",
                "summary": [],
                "encrypted_content": "opaque-provider-bound-payload"
            }]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            0
        );
        assert_eq!(body["input"][0]["id"], "vendor_encrypted_reasoning");
        assert_eq!(body["input"][0]["status"], "completed");
    }

    #[test]
    fn map_reasoning_effort_handles_ultra_per_mode() {
        // passthrough 面向枚举未知的通用上游：ultra 与 max/xhigh 一样原值透传，
        // 让声明了该档位的上游能收到用户选择。
        assert_eq!(map_reasoning_effort("ultra", None, None), Some("ultra"));
        // 已知枚举的专用模式钳到自身最高合法档，而不是走 None 被静默丢弃。
        assert_eq!(
            map_reasoning_effort("ultra", Some("deepseek"), None),
            Some("max")
        );
        assert_eq!(
            map_reasoning_effort("ultra", Some("low_high"), None),
            Some("high")
        );
        assert_eq!(
            map_reasoning_effort("ultra", Some("openrouter"), None),
            Some("xhigh")
        );
        // 真正的未知值仍然丢弃，防上游 400。
        assert_eq!(map_reasoning_effort("turbo", None, None), None);
    }

    #[test]
    fn responses_request_with_stream_injects_include_usage() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["stream"], true);
        assert_eq!(result["stream_options"]["include_usage"], true);
    }

    #[test]
    fn responses_request_without_stream_omits_stream_options() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(result.get("stream_options").is_none());
    }

    #[test]
    fn responses_request_to_chat_preserves_trailing_codex_local_compaction_handoff() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": codex_local_handoff_text("The user has sent a new message: continue.")
                }]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result_messages(&result);
        let text = messages[0]["content"].as_str().unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(
            text,
            codex_local_handoff_text("The user has sent a new message: continue.")
        );
        assert!(!text.contains("<conversation-checkpoint>"));
    }

    #[test]
    fn user_role_context_followed_by_user_preserves_both_messages_verbatim() {
        let follow_up = " \nContinue the task.\n ";
        for context in [
            codex_local_handoff_text("Continue from checkpoint."),
            "<subagent_notification>done</subagent_notification>".to_string(),
            "<turn_aborted>interrupted</turn_aborted>".to_string(),
        ] {
            let context = format!(" \n{context}\n ");
            for content in [
                json!(context),
                json!([{"type": "input_text", "text": context}]),
            ] {
                let result = convert_test_input(vec![
                    json!({"role": "user", "content": content}),
                    json!({"role": "user", "content": follow_up}),
                ]);

                assert_eq!(
                    result["messages"],
                    json!([
                        {"role": "user", "content": context},
                        {"role": "user", "content": follow_up}
                    ])
                );
            }
        }
    }

    #[test]
    fn responses_request_to_chat_keeps_trailing_notification_as_user() {
        let notification = "<subagent_notification>done</subagent_notification>";
        let input = json!({
            "model": "kimi-k2.6",
            "input": [
                {"role": "user", "content": "Finish the task."},
                {"role": "assistant", "content": "Waiting for the worker."},
                {"role": "user", "content": notification},
                {"type": "reasoning", "summary": []}
            ]
        });
        let result = responses_to_chat_completions(input).unwrap();
        let last = result_messages(&result).last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], notification);
    }

    #[test]
    fn prepared_request_preserves_codex_local_compaction_handoff() {
        let handoff = codex_local_handoff_text("The user has sent a new message: continue.");
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": handoff
                }]
            }]
        });

        let result = responses_to_chat_completions_prepared(input, None).unwrap();
        let messages = result_messages(&result);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert!(messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with(CODEX_LOCAL_COMPACTION_HANDOFF_PREFIX));
    }

    #[test]
    fn responses_request_merges_include_usage_into_existing_stream_options() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true,
            "stream_options": {"continuous_usage_stats": true}
        });

        let result = responses_to_chat_completions(input).unwrap();

        // 既补上 include_usage，又保留客户端原有的 stream_options 字段。
        assert_eq!(result["stream_options"]["include_usage"], true);
        assert_eq!(result["stream_options"]["continuous_usage_stats"], true);
    }

    #[test]
    fn responses_request_maps_input_file_content_parts() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this."},
                    {
                        "type": "input_file",
                        "file_id": "file_123",
                        "file_url": "https://example.com/spec.pdf",
                        "filename": "spec.pdf"
                    },
                    {
                        "type": "input_audio",
                        "input_audio": {
                            "data": "UklGRg==",
                            "format": "wav"
                        }
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "file");
        assert_eq!(content[1]["file"]["file_id"], "file_123");
        assert!(content[1]["file"].get("file_url").is_none());
        assert_eq!(content[1]["file"]["filename"], "spec.pdf");
        assert_eq!(content[2]["type"], "input_audio");
        assert_eq!(content[2]["input_audio"]["format"], "wav");
    }

    #[test]
    fn responses_request_does_not_emit_chat_file_for_url_only_input_file() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this URL file."},
                    {
                        "type": "input_file",
                        "file_url": "https://example.com/spec.pdf"
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["messages"][0]["content"], "Summarize this URL file.");
    }

    #[test]
    fn responses_request_maps_top_level_input_file_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "input_file",
                    "file_id": "file_top",
                    "filename": "top.pdf"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(result["messages"][0]["role"], "user");
        assert_eq!(content[0]["type"], "file");
        assert_eq!(content[0]["file"]["file_id"], "file_top");
        assert_eq!(content[0]["file"]["filename"], "top.pdf");
    }

    #[test]
    fn top_level_user_content_part_clears_pending_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"text": "stale reasoning"}]
                },
                {
                    "type": "input_text",
                    "text": "Please run the tool."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Please run the tool.");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["reasoning_content"], "tool call");
    }

    #[test]
    fn responses_request_to_chat_maps_messages_tools_and_limits() {
        let input = json!({
            "model": "gpt-5.4",
            "instructions": "You are concise.",
            "input": [
                {
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "Weather?"},
                        {"type": "input_image", "image_url": "data:image/png;base64,abc"},
                        {"type": "input_text", "text": "Use Celsius."}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Tokyo\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Sunny"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"},
                "strict": true
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "max_output_tokens": 100,
            "reasoning": {"effort": "high"},
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["model"], "gpt-5.4");
        assert_eq!(result["messages"][0]["role"], "system");
        assert_eq!(result["messages"][1]["role"], "user");
        assert_eq!(result["messages"][1]["content"][0]["type"], "text");
        assert_eq!(result["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(result["messages"][1]["content"][2]["type"], "text");
        assert_eq!(result["messages"][1]["content"][2]["text"], "Use Celsius.");
        assert_eq!(result["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(result["messages"][3]["role"], "tool");
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(result["tools"][0]["function"]["strict"], true);
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
        assert_eq!(result["max_completion_tokens"], 100);
        assert_eq!(result["reasoning_effort"], "high");
    }

    #[test]
    fn responses_request_to_chat_omits_missing_tool_description() {
        // A missing description must be omitted, not serialized as null —
        // strict OpenAI-compatible upstreams reject the whole request on a
        // null value (400 "expected string, received null").
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ],
            "tools": [
                {"type": "function", "name": "no_desc", "parameters": {"type": "object"}},
                {"type": "function", "name": "with_desc", "description": "Has one", "parameters": {"type": "object"}}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert!(tools[0]["function"].get("description").is_none());
        assert_eq!(tools[1]["function"]["description"], "Has one");
    }

    #[test]
    fn responses_request_to_chat_defaults_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "codex_app__automation_update",
                "description": "Update an automation.",
                "parameters": null
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation.",
                    "parameters": null
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_missing_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation."
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_normalizes_explicit_null_tool_parameter_type() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "type": null,
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["properties"]["query"]["type"], "string");
        assert_eq!(parameters["required"], json!(["query"]));
    }

    #[test]
    fn responses_request_to_chat_defaults_top_level_one_of_tool_parameters_to_object() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"id": {"type": "string"}}
                        },
                        {
                            "type": "object",
                            "properties": {"slug": {"type": "string"}}
                        }
                    ]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(
            parameters["oneOf"],
            json!([
                {
                    "type": "object",
                    "properties": {"id": {"type": "string"}}
                },
                {
                    "type": "object",
                    "properties": {"slug": {"type": "string"}}
                }
            ])
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_tool_search_contract() {
        let parameters = json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search all deferred tools by capability."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 8
                }
            },
            "required": ["query"],
            "additionalProperties": false
        });
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "tool_search",
                "description": "Available sources: GitHub, Sites, and Codex Apps.",
                "parameters": parameters
            }],
            "input": "Find a tool."
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tool = &result["tools"][0]["function"];

        assert_eq!(
            tool["description"],
            "Available sources: GitHub, Sites, and Codex Apps."
        );
        assert_eq!(tool["parameters"], parameters);
    }

    #[test]
    fn responses_request_to_chat_exposes_tool_search_and_loaded_namespace_tools() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "arguments": {"query": "Gmail search emails", "limit": 5}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp__codex_apps__gmail",
                        "description": "Find and reference emails from your inbox.",
                        "tools": [{
                            "type": "function",
                            "name": "_search_emails",
                            "description": "Search Gmail for emails matching a query.",
                            "strict": false,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "query": {"type": "string"},
                                    "max_results": {"type": "integer"}
                                },
                                "required": ["query"]
                            }
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Search unread inbox mail."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().unwrap();
        let tool_names = tools
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>();

        assert!(tool_names.contains(&"tool_search"));
        assert!(tool_names.contains(&"mcp__codex_apps__gmail___search_emails"));
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["name"],
            "tool_search"
        );
        assert_eq!(result["messages"][1]["role"], "tool");
        assert_eq!(result["messages"][1]["tool_call_id"], "call_tool_search_1");
        assert!(result["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("mcp__codex_apps__gmail"));
    }

    #[test]
    fn responses_request_to_chat_maps_custom_tool_and_choice() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch to files."
            }],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [{
                "type": "custom_tool_call",
                "id": "ctc_1",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** End Patch"
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["tools"][0]["function"]["name"], "apply_patch");
        assert_eq!(
            result["tools"][0]["function"]["parameters"]["required"][0],
            "input"
        );
        assert_eq!(result["tool_choice"]["function"]["name"], "apply_patch");
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["arguments"],
            r#"{"input":"*** Begin Patch\n*** End Patch"}"#
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_custom_tool_metadata_in_description() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Use the `apply_patch` tool to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.",
                "format": {
                    "type": "grammar",
                    "syntax": "lark",
                    "definition": "start: begin_patch hunk+ end_patch"
                }
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let description = result["tools"][0]["function"]["description"]
            .as_str()
            .unwrap();

        assert!(description.starts_with("Original tool definition:"));
        assert!(!description.contains("Original Codex tool definition"));
        assert!(description.contains("\"type\":\"custom\""));
        assert!(description.contains("\"format\":"));
        assert!(description.contains("\"syntax\":\"lark\""));
    }

    #[test]
    fn responses_request_to_chat_uses_provider_reasoning_effort_for_deepseek_model() {
        let input = json!({
            "model": "deepseek-v4-pro",
            "input": "hello",
            "reasoning": {"effort": "xhigh"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            output_format: Some("reasoning_content".to_string()),
            effort_levels: None,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "enabled");
        assert_eq!(result["reasoning_effort"], "max");
    }

    #[test]
    fn chat_usage_to_responses_usage_maps_deepseek_cache_hit_tokens() {
        // DeepSeek Chat 的文档化缓存命中字段也要进 Responses 的
        // input_tokens_details（issue #6073 关联）：当上游只发该字段、不镜像
        // prompt_tokens_details.cached_tokens 时（如部分中转），少了这个兜底，
        // 路由模式下合成的 response.completed 里 cached_tokens 为 0，
        // Codex 侧会话记录与本地日志都拿不到缓存命中。
        let usage = json!({
            "prompt_tokens": 1000,
            "completion_tokens": 100,
            "total_tokens": 1100,
            "prompt_cache_hit_tokens": 600,
            "prompt_cache_miss_tokens": 400
        });

        let result = chat_usage_to_responses_usage(Some(&usage));
        assert_eq!(result["input_tokens"], 1000);
        assert_eq!(result["output_tokens"], 100);
        assert_eq!(result["input_tokens_details"]["cached_tokens"], 600);
        assert_eq!(result["input_tokens_details"]["cache_write_tokens"], 0);
    }

    #[test]
    fn responses_request_to_chat_maps_openrouter_to_native_reasoning_object() {
        // OpenRouter 平台形态：原生 reasoning:{effort} 对象 + "openrouter" 值映射
        // （与 infer_aggregator_platform_config 推断出的配置保持一致）。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            output_format: Some("auto".to_string()),
            effort_levels: None,
        };

        // max 不在 OpenRouter 枚举内（见 openclaw#77350），必须钳成 xhigh，
        // 且写进原生 reasoning 对象，而非顶层 reasoning_effort 别名。
        let input = json!({
            "model": "deepseek/deepseek-chat-v3.1",
            "input": "hello",
            "reasoning": {"effort": "max"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["reasoning"]["effort"], "xhigh");
        assert!(result.get("reasoning_effort").is_none());
        // thinking_param=none：即使 supports_effort 把 supports_thinking 带成 true，
        // 也不写任何 thinking 字段（OpenRouter 不认 thinking:{type}）。
        assert!(result.get("thinking").is_none());

        // 合法档位原样透传。
        let input_high = json!({
            "model": "deepseek/deepseek-chat-v3.1",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });
        let result_high =
            responses_to_chat_completions_with_reasoning(input_high, Some(&config)).unwrap();
        assert_eq!(result_high["reasoning"]["effort"], "high");
        assert!(result_high.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_passes_explicit_none_through_for_openrouter() {
        // OpenRouter 原生 reasoning 对象支持显式关闭：effort=none 应忠实转发为
        // {"reasoning":{"effort":"none"}}，而非被吞掉——否则默认开思考的模型无法关闭，
        // 带来行为与成本偏差。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            output_format: Some("auto".to_string()),
            effort_levels: None,
        };

        let input = json!({
            "model": "openai/gpt-5",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["reasoning"]["effort"], "none");
        // none 不是 OpenAI 顶层 reasoning_effort 的合法枚举，不写顶层别名；也不写 thinking。
        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_drops_explicit_none_for_top_level_effort_provider() {
        // 对照：顶层 reasoning_effort 平台（DeepSeek/OpenAI 风格）的 effort 枚举不含 none，
        // 显式 none 不应透传成 reasoning_effort:"none"（会被上游拒），仅走 thinking 关闭路径。
        // 锁定「none 透传仅限 reasoning.effort 形态」的边界，防止回归。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            output_format: Some("reasoning_content".to_string()),
            effort_levels: None,
        };

        let input = json!({
            "model": "deepseek-v4-pro",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        // thinking 关闭信号照发；但不写 reasoning_effort，也不写原生 reasoning 对象。
        assert_eq!(result["thinking"]["type"], "disabled");
        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("reasoning").is_none());
    }

    #[test]
    fn responses_request_to_chat_clamps_zen_effort_to_model_declared_levels() {
        // OpenCode Zen 平台形态 + 逐模型档位钳制（表数据镜像 models.dev：glm-5.2
        // 仅声明 high|max）。锁定：统一并集映射会把 Codex 默认的 medium 发给只声明
        // high|max 的 glm-5.2（恰好是预设默认模型），严格校验的网关会报错；
        // 低档一律上钳到最近合法档，超出最高档（含 Codex 扩展档 ultra）取最高合法档。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("zen".to_string()),
            output_format: Some("reasoning_content".to_string()),
            effort_levels: Some(vec!["high".to_string(), "max".to_string()]),
        };

        for (input_effort, expected) in [
            ("minimal", "high"),
            ("low", "high"),
            ("medium", "high"),
            ("high", "high"),
            ("xhigh", "max"),
            ("max", "max"),
            ("ultra", "max"),
        ] {
            let input = json!({
                "model": "glm-5.2",
                "input": "hello",
                "reasoning": {"effort": input_effort}
            });
            let result =
                responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();
            assert_eq!(
                result["reasoning_effort"], expected,
                "effort={input_effort}"
            );
            // 写成顶层 reasoning_effort；不发任何 thinking 字段
            // （网关只认平台归一参数，不认厂商 thinking 形状）。
            assert!(result.get("thinking").is_none());
        }
    }

    #[test]
    fn responses_request_to_chat_zen_preserves_low_when_model_declares_it() {
        // deepseek-v4-flash 声明 low|high|max：low 合法原样透传，medium 上钳 high，
        // xhigh 上钳 max——回归锁：旧 deepseek 厂商分支把非 max 一律归 high，
        // 逐模型钳制不得比那更差，也不得发出声明外的值。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("zen".to_string()),
            output_format: Some("reasoning_content".to_string()),
            effort_levels: Some(vec![
                "low".to_string(),
                "high".to_string(),
                "max".to_string(),
            ]),
        };

        for (input_effort, expected) in [
            ("minimal", "low"),
            ("low", "low"),
            ("medium", "high"),
            ("xhigh", "max"),
        ] {
            let input = json!({
                "model": "deepseek-v4-flash",
                "input": "hello",
                "reasoning": {"effort": input_effort}
            });
            let result =
                responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();
            assert_eq!(
                result["reasoning_effort"], expected,
                "effort={input_effort}"
            );
        }
    }

    #[test]
    fn responses_request_to_chat_zen_single_level_model_clamps_everything_to_max() {
        // kimi-k3 仅声明 max（全模型交集不存在，统一映射覆盖不了它——必须逐模型）：
        // 任何请求档都钳到 max。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("zen".to_string()),
            output_format: Some("reasoning_content".to_string()),
            effort_levels: Some(vec!["max".to_string()]),
        };

        for input_effort in ["minimal", "medium", "high", "max"] {
            let input = json!({
                "model": "kimi-k3",
                "input": "hello",
                "reasoning": {"effort": input_effort}
            });
            let result =
                responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();
            assert_eq!(result["reasoning_effort"], "max", "effort={input_effort}");
        }
    }

    #[test]
    fn responses_request_to_chat_omits_zen_effort_without_model_levels() {
        // 模型未在目录声明 effort（toggle/budget 型如 glm-5.1、qwen 系，或目录未收录）
        // → 完全不发 reasoning_effort，避免给严格校验的网关送无法核实的值。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("zen".to_string()),
            output_format: Some("reasoning_content".to_string()),
            effort_levels: None,
        };

        let input = json!({
            "model": "glm-5.1",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_thinking_only_provider_without_effort() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
            effort_levels: None,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "enabled");
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_enable_thinking_provider() {
        let input = json!({
            "model": "qwen3-max",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
            effort_levels: None,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn chat_response_to_responses_extracts_reasoning_details() {
        let input = json!({
            "id": "chatcmpl_minimax",
            "object": "chat.completion",
            "created": 123,
            "model": "MiniMax-M2.7",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_details": [
                        {"type": "reasoning_text", "text": "Need to inspect the code."}
                    ],
                    "content": "Done"
                },
                "finish_reason": "stop"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "Need to inspect the code."
        );
        assert_eq!(result["output"][1]["content"][0]["text"], "Done");
    }

    #[test]
    fn chat_response_message_item_id_uses_canonical_msg_prefix() {
        let input = json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "stop"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();
        let message_id = result["output"][0]["id"].as_str().unwrap();

        assert!(message_id.starts_with("msg_"), "message id: {message_id}");
        let suffix = &message_id["msg_".len()..];
        assert_eq!(suffix.len(), 32);
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn responses_request_to_chat_normalizes_codex_internal_roles() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        {"type": "input_text", "text": "Follow project instructions."}
                    ]
                },
                {
                    "type": "message",
                    "role": "latest_reminder",
                    "content": "Keep the reply brief."
                },
                {
                    "type": "message",
                    "role": "unknown_codex_role",
                    "content": "Fallback content."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Follow project instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Keep the reply brief.");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"], "Fallback content.");
    }

    #[test]
    fn responses_request_to_chat_preserves_mid_stream_instruction_position() {
        let input = json!({
            "model": "MiniMax-M2.7",
            "instructions": "You are Codex.",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Permissions block"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "AGENTS.md"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Collaboration Mode: Default"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        for (idx, msg) in messages.iter().enumerate() {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap();
            if idx == 0 {
                assert_eq!(role, "system", "first message must be system");
            } else {
                assert_ne!(
                    role, "system",
                    "no system role allowed past index 0 (got at {idx})"
                );
            }
        }

        let head_content = messages[0]["content"].as_str().unwrap();
        assert!(head_content.contains("You are Codex."));
        assert!(head_content.contains("Permissions block"));
        assert!(!head_content.contains("Collaboration Mode: Default"));
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"], "Collaboration Mode: Default");
    }

    #[test]
    fn additional_tools_carrier_is_lifted_not_converted_to_a_message() {
        // Shape from #7451: Codex 0.154+ ships extra tools in an
        // `additional_tools` input carrier (role `developer`, no `content`).
        let input = json!({
            "model": "agnes-3.0-flash",
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_a8d5b9f5",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "description": "",
                            "tools": [
                                {
                                    "type": "function",
                                    "name": "exec_command",
                                    "description": "Run a shell command.",
                                    "strict": false,
                                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
                                }
                            ]
                        },
                        {
                            "type": "function",
                            "name": "wait",
                            "description": "Waits on a yielded exec cell.",
                            "strict": false,
                            "parameters": {"type": "object", "properties": {"cell_id": {"type": "string"}}, "required": ["cell_id"]}
                        }
                    ]
                },
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Codex, a coding agent."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        // The carrier is not a message: every emitted message must carry
        // real content, and the developer instruction must remain the only
        // system head.
        for (idx, message) in messages.iter().enumerate() {
            assert!(
                !matches!(message.get("content"), None | Some(Value::Null)),
                "messages[{idx}] lost its content: {message}"
            );
        }
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are Codex, a coding agent.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "你好");

        // The carried tools survive as flattened chat tools.
        let tool_names: Vec<&str> = result["tools"]
            .as_array()
            .expect("carried tools must be lifted into top-level tools")
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert!(
            tool_names.contains(&"functions__exec_command"),
            "{tool_names:?}"
        );
        assert!(tool_names.contains(&"wait"), "{tool_names:?}");
    }

    #[test]
    fn additional_tools_carrier_tools_dedup_against_top_level_tools() {
        let input = json!({
            "model": "m",
            "tools": [
                {"type": "function", "name": "wait", "description": "Top-level wait.", "parameters": {"type": "object", "properties": {}}}
            ],
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [
                        {"type": "function", "name": "wait", "description": "Carried wait.", "parameters": {"type": "object", "properties": {}}}
                    ]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();

        let tools = result["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "duplicate carried tool must be dropped");
        assert_eq!(tools[0]["function"]["name"], "wait");
        assert_eq!(tools[0]["function"]["description"], "Top-level wait.");
    }

    #[test]
    fn plain_developer_messages_convert_without_additional_tools_carrier() {
        // No carrier present: developer messages keep mapping to system and
        // no tools array is fabricated.
        let input = json!({
            "model": "m",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Instructions."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert!(result.get("tools").is_none());
    }

    #[test]
    fn collapse_system_messages_preserves_non_system_order() {
        let input = vec![
            json!({"role": "system", "content": "S1"}),
            json!({"role": "user", "content": "U1"}),
            json!({"role": "assistant", "content": "A1"}),
            json!({"role": "system", "content": "S2"}),
            json!({"role": "user", "content": "U2"}),
        ];
        let out = collapse_system_messages_to_head(input);

        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[0]["content"], "S1");
        assert_eq!(out[1]["content"], "U1");
        assert_eq!(out[2]["content"], "A1");
        assert_eq!(out[3]["role"], "user");
        assert_eq!(out[3]["content"], "S2");
        assert_eq!(out[4]["content"], "U2");
    }

    #[test]
    fn responses_request_to_chat_passes_reasoning_content_back_to_assistant_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Need to inspect the repo."}
                    ]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "I will check the files."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I will check the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Need to inspect the repo."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_previous_assistant() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "I checked the files."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "The answer came from README."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I checked the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "The answer came from README."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_embedded_assistant_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "I need to preserve thinking history.",
                    "content": "Done."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "I need to preserve thinking history."
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_trailing_reasoning_after_embedded_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "Embedded thought.",
                    "content": "Done."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Trailing thought."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Embedded thought.\n\nTrailing thought."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_recovers_reasoning_from_function_call_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}",
                    "reasoning_content": "Need to read a file."
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_injects_placeholder_reasoning_for_bare_tool_call() {
        // 历史恢复 miss 时，带 tool_calls 的 assistant 消息没有任何可用 reasoning，
        // 必须补占位，否则 kimi/Moonshot thinking 模型会拒绝整个请求。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "tool call");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_synthesizes_pair_for_delegation_output_without_call_id() {
        let orphan_id = "fco_01a06d0e-8951-7b63-9df9-51d972092286";
        let input = json!({
            "model": "kimi-k3",
            "input": [
                {
                    "type": "function_call_output",
                    "id": orphan_id,
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "<codex_delegation><input>do it</input></codex_delegation>"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        let expected_call_id = format!("call_ccswitch_{}", short_sha256_hex(orphan_id.as_bytes()));

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], expected_call_id);
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["name"],
            "codex_app__send_message_to_thread"
        );
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], expected_call_id);
        assert_eq!(
            messages[1]["content"],
            "<codex_delegation><input>do it</input></codex_delegation>"
        );
    }

    #[test]
    fn responses_request_to_chat_synthesizes_pair_for_automation_output_without_call_id() {
        let orphan_id = "fco_automation_update";
        let input = json!({
            "model": "kimi-k3",
            "input": [
                {
                    "type": "function_call_output",
                    "id": orphan_id,
                    "name": "automation_update",
                    "namespace": "codex_app",
                    "output": "Automation: 每日投资策略"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        let expected_call_id = format!("call_ccswitch_{}", short_sha256_hex(orphan_id.as_bytes()));

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], expected_call_id);
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["name"],
            "codex_app__automation_update"
        );
        assert_eq!(messages[0]["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], expected_call_id);
        assert_eq!(messages[1]["content"], "Automation: 每日投资策略");
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_forward_to_following_assistant() {
        // 回归：reasoning 必须前向附挂到其后的 assistant 消息，不得回溯拼进
        // 上一条 assistant。此前多轮序列 [r1, m1, r2, m2] 中 r2 会被拼到 m1
        // 尾部、 m2 丢失 reasoning_content，思考型模型（kimi 等）因此中途"断片"。
        // 连续 assistant 合并后（见 merge_consecutive_assistant_messages），同一
        // 回合的 文本+工具调用 合成单条消息，真正的回合边界由 tool 消息区隔。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "first thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "First answer."
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "second thought"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "result"
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "third thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "Second answer."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        // 第一回合：文本+工具调用合并为单条 assistant，reasoning 按序保留
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "First answer.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            messages[0]["reasoning_content"],
            "first thought\n\nsecond thought"
        );
        assert_eq!(messages[1]["role"], "tool");
        // 第二回合的 reasoning 不得回溯污染第一回合
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "Second answer.");
        assert_eq!(messages[2]["reasoning_content"], "third thought");
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_merges_assistant_text_with_following_tool_call() {
        // 回归（kimi-k3 长循环中断，2026-08-26）：Codex 把同一 assistant 回合回放为
        // message + function_call 两个 item，顺序转换器曾产出连续两条 assistant
        // 消息（文本一条、tool_calls 一条、reasoning 重复）。实测该形态使 kimi-k3
        // 在长工具循环里以 ~60% 概率纯文本 stop 提前收回合（事故请求体重放
        // 6/10 vs 合并后 0/10）。同一回合必须合并为单条，且重复 reasoning 去重。
        let input = json!({
            "model": "kimi-k3",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "same thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "继续提取后半部分的回答。"
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "ok"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "继续提取后半部分的回答。");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        // reasoning 不重复、也不被占位符污染
        assert_eq!(messages[0]["reasoning_content"], "same thought");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_keeps_reasoning_on_final_answer_after_tool_call() {
        // 回归（Kimi 契约）：[reasoning, function_call, output, reasoning, message]
        // 最后一个纯文本 assistant 必须保留自己的 reasoning_content，且该 reasoning
        // 不得被回溯拼进前面的 tool-call 消息（否则上游历史里 tool-call 消息的思考
        // 被污染、最终答复消息反而没有 reasoning_content）。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "need to read a file"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "now I can answer"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "The file says hello."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to read a file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "The file says hello.");
        assert_eq!(messages[2]["reasoning_content"], "now I can answer");
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_multiple_tool_calls_adjacent_to_outputs() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call",
                    "call_id": "call_2",
                    "name": "list_files",
                    "arguments": "{\"path\":\"src\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_2",
                    "output": ["main.rs", "lib.rs"]
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call_2");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert_eq!(messages[2]["content"], "[\"main.rs\",\"lib.rs\"]");
        assert_eq!(messages[3]["role"], "user");
    }

    #[test]
    fn responses_request_to_chat_canonicalizes_json_string_tool_payloads() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{ \"b\": 2, \"a\": 1 }"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{ \"z\": true, \"a\": [2, 1] }"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"a":1,"b":2}"#
        );
        assert_eq!(messages[1]["content"], r#"{"a":[2,1],"z":true}"#);
    }

    #[test]
    fn responses_request_to_chat_preserves_plain_text_tool_output() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "not json"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "plain text result"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            "not json"
        );
        assert_eq!(messages[1]["content"], "plain text result");
    }

    #[test]
    fn responses_request_to_chat_moves_tool_image_to_synthetic_user_message() {
        let data_url = large_test_image_data_url();
        let result = convert_test_input(vec![
            test_function_call("call_image"),
            test_function_output(
                "call_image",
                json!([
                    {"type": "input_text", "text": "screenshot follows"},
                    {"type": "input_image", "image_url": data_url.clone()}
                ]),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        assert!(messages[1]["content"].is_string());
        let tool_content: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool_content[0]["text"], "screenshot follows");
        assert_eq!(tool_content[1]["type"], "text");
        assert_eq!(tool_content[1]["text"], TOOL_RESULT_MEDIA_MOVED_MARKER);
        assert!(!messages[1]["content"].as_str().unwrap().contains(&data_url));

        assert_eq!(
            messages[2]["content"][0]["text"],
            "[cc-switch: media output of tool call call_image]"
        );
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
        assert_eq!(messages[2]["content"][1]["image_url"]["url"], data_url);
    }

    #[test]
    fn responses_request_to_chat_groups_parallel_media_after_all_tool_outputs() {
        let first_url = large_test_image_data_url();
        let second_payload = "MCP_TOOL_MEDIA_SENTINEL";
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_call("call_2"),
            test_function_output(
                "call_1",
                json!({"type": "input_image", "image_url": first_url.clone()}),
            ),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "keep outputs adjacent"}]
            }),
            test_function_output(
                "call_2",
                json!({
                    "type": "image",
                    "mimeType": "image/webp",
                    "data": second_payload
                }),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "tool", "user"]
        );
        assert_eq!(messages[0]["reasoning_content"], "keep outputs adjacent");
        assert_ne!(messages[0]["reasoning_content"], "tool call");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert!(messages[1]["content"].is_string());
        assert!(messages[2]["content"].is_string());
        assert!(!messages[1]["content"]
            .as_str()
            .unwrap()
            .contains(&first_url));
        assert!(!messages[2]["content"]
            .as_str()
            .unwrap()
            .contains(second_payload));
        assert_eq!(messages[3]["content"].as_array().unwrap().len(), 4);
        assert_eq!(
            messages[3]["content"][3]["image_url"]["url"],
            format!("data:image/webp;base64,{second_payload}")
        );
    }

    #[test]
    fn responses_request_to_chat_flushes_media_before_next_tool_call_batch() {
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_output(
                "call_1",
                json!({
                    "type": "input_image",
                    "image_url": large_test_image_data_url()
                }),
            ),
            test_function_call("call_2"),
            test_function_output("call_2", json!("second result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[3]["tool_calls"][0]["id"], "call_2");
        assert_eq!(messages[4]["tool_call_id"], "call_2");
    }

    #[test]
    fn responses_request_to_chat_flushes_media_before_real_user_messages() {
        let boundaries = [
            json!({"type": "input_text", "text": "continue"}),
            json!({"type": "future_message", "role": "user", "content": "continue"}),
        ];

        for boundary in boundaries {
            let result = convert_test_input(vec![
                test_function_call("call_1"),
                test_function_output(
                    "call_1",
                    json!({
                        "type": "input_image",
                        "image_url": large_test_image_data_url()
                    }),
                ),
                boundary,
            ]);
            let messages = result_messages(&result);

            assert_eq!(
                message_roles(&result),
                vec!["assistant", "tool", "user", "user"]
            );
            assert!(messages[2]["content"].is_array());
            assert_eq!(messages[3]["role"], "user");
        }
    }

    #[test]
    fn responses_request_to_chat_handles_raw_data_url_thresholds() {
        let large = large_test_image_data_url();
        let large_result = convert_test_input(vec![
            test_function_call("call_large"),
            test_function_output("call_large", Value::String(large.clone())),
        ]);
        let large_messages = result_messages(&large_result);

        assert_eq!(
            message_roles(&large_result),
            vec!["assistant", "tool", "user"]
        );
        assert_eq!(large_messages[1]["content"], TOOL_RESULT_MEDIA_MOVED_MARKER);
        assert_eq!(large_messages[2]["content"][1]["image_url"]["url"], large);

        let small = "data:image/png;base64,YWJj";
        let small_result = convert_test_input(vec![
            test_function_call("call_small"),
            test_function_output("call_small", json!(small)),
        ]);
        assert_eq!(message_roles(&small_result), vec!["assistant", "tool"]);
        assert_eq!(small_result["messages"][1]["content"], small);
    }

    #[test]
    fn responses_request_to_chat_maps_supported_structured_image_shapes() {
        let cases = vec![
            (
                json!({
                    "type": "input_image",
                    "image_url": {"url": "https://example.com/input.png"},
                    "detail": "high"
                }),
                "https://example.com/input.png",
                Some("high"),
            ),
            (
                json!({
                    "type": "image_url",
                    "image_url": "https://example.com/chat-string.png"
                }),
                "https://example.com/chat-string.png",
                None,
            ),
            (
                json!({
                    "type": "image_url",
                    "image_url": {
                        "url": "https://example.com/chat-object.png",
                        "detail": "low"
                    }
                }),
                "https://example.com/chat-object.png",
                Some("low"),
            ),
            (
                json!({"image_url": "data:image/gif;base64,LOOSE_SENTINEL"}),
                "data:image/gif;base64,LOOSE_SENTINEL",
                None,
            ),
            (
                json!({
                    "type": "image",
                    "source": {
                        "media_type": "image/jpeg",
                        "data": "ANTHROPIC_SENTINEL"
                    }
                }),
                "data:image/jpeg;base64,ANTHROPIC_SENTINEL",
                None,
            ),
            (
                json!({
                    "type": "image",
                    "mimeType": "image/webp",
                    "data": "MCP_SENTINEL"
                }),
                "data:image/webp;base64,MCP_SENTINEL",
                None,
            ),
        ];

        for (index, (output, expected_url, expected_detail)) in cases.into_iter().enumerate() {
            let call_id = format!("call_shape_{index}");
            let result = convert_test_input(vec![
                test_function_call(&call_id),
                test_function_output(&call_id, output),
            ]);
            let image = &result["messages"][2]["content"][1];

            assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
            assert_eq!(image["type"], "image_url");
            assert_eq!(image["image_url"]["url"], expected_url);
            match expected_detail {
                Some(detail) => assert_eq!(image["image_url"]["detail"], detail),
                None => assert!(image["image_url"].get("detail").is_none()),
            }
        }
    }

    #[test]
    fn responses_request_to_chat_extracts_media_from_json_string_and_content_wrapper() {
        let output = json!({
            "content": [
                {"type": "input_text", "text": "MCP response"},
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": "STRING_MCP_SENTINEL"
                }
            ]
        })
        .to_string();
        let result = convert_test_input(vec![
            test_function_call("call_string"),
            test_function_output("call_string", Value::String(output)),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        let tool_content: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool_content["content"][0]["text"], "MCP response");
        assert_eq!(
            tool_content["content"][1]["text"],
            TOOL_RESULT_MEDIA_MOVED_MARKER
        );
        assert!(!messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("STRING_MCP_SENTINEL"));
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,STRING_MCP_SENTINEL"
        );
    }

    #[test]
    fn responses_request_to_chat_extracts_tool_files_and_audio() {
        let result = convert_test_input(vec![
            test_function_call("call_media"),
            test_function_output(
                "call_media",
                json!({
                    "content": [
                        {
                            "type": "input_file",
                            "file_id": "file_123",
                            "filename": "report.pdf"
                        },
                        {
                            "type": "input_audio",
                            "input_audio": {"data": "AUDIO_SENTINEL", "format": "wav"}
                        }
                    ]
                }),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        assert_eq!(messages[2]["content"][1]["type"], "file");
        assert_eq!(messages[2]["content"][1]["file"]["file_id"], "file_123");
        assert_eq!(messages[2]["content"][2]["type"], "input_audio");
        assert_eq!(
            messages[2]["content"][2]["input_audio"]["data"],
            "AUDIO_SENTINEL"
        );
    }

    #[test]
    fn responses_request_to_chat_extracts_custom_and_tool_search_output_media() {
        let cases = [
            (
                json!({
                    "type": "custom_tool_call",
                    "call_id": "call_custom",
                    "name": "render",
                    "input": "draw"
                }),
                json!({
                    "type": "custom_tool_call_output",
                    "call_id": "call_custom",
                    "status": "completed",
                    "output": {
                        "content": [{
                            "type": "input_image",
                            "image_url": "data:image/png;base64,CUSTOM_SENTINEL"
                        }]
                    }
                }),
            ),
            (
                json!({
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "arguments": {"query": "image tool"}
                }),
                json!({
                    "type": "tool_search_output",
                    "call_id": "call_search",
                    "status": "completed",
                    "output": {
                        "content": [{
                            "type": "image",
                            "mimeType": "image/png",
                            "data": "SEARCH_SENTINEL"
                        }]
                    }
                }),
            ),
        ];

        for (call, output) in cases {
            let expected_type = output["type"].as_str().unwrap().to_string();
            let result = convert_test_input(vec![call, output]);
            let messages = result_messages(&result);
            let tool_content: Value =
                serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();

            assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
            assert_eq!(tool_content["type"], expected_type);
            assert_eq!(tool_content["status"], "completed");
            assert_eq!(
                tool_content["output"]["content"][0]["text"],
                TOOL_RESULT_MEDIA_MOVED_MARKER
            );
        }
    }

    #[test]
    fn responses_request_to_chat_clamps_stringified_custom_output_residual_base64() {
        let encoded_output = json!({
            "content": [
                {
                    "type": "input_image",
                    "image_url": "data:image/png;base64,CUSTOM_STRING_IMAGE_SENTINEL"
                },
                {
                    "type": "video",
                    "data": "A".repeat(20_000)
                }
            ]
        })
        .to_string();
        let result = convert_test_input(vec![
            json!({
                "type": "custom_tool_call",
                "call_id": "call_custom_string",
                "name": "render",
                "input": "draw"
            }),
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_custom_string",
                "status": "completed",
                "output": encoded_output
            }),
        ]);
        let messages = result_messages(&result);
        let tool_item: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        let rewritten = tool_item["output"].as_str().unwrap();

        assert!(rewritten.contains("[cc-switch: omitted 20000 bytes]"));
        assert!(!rewritten.contains(&"A".repeat(64)));
        assert!(!rewritten.contains("CUSTOM_STRING_IMAGE_SENTINEL"));
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
    }

    #[test]
    fn responses_request_to_chat_rejects_false_positive_media_shapes() {
        let outputs = [
            json!({"type": "image", "name": "business metadata"}),
            json!({
                "type": "image",
                "mimeType": "text/plain",
                "data": "NOT_AN_IMAGE"
            }),
            json!({
                "image_url": {
                    "url": "https://example.com/search-thumbnail.png"
                }
            }),
        ];

        for (index, output) in outputs.into_iter().enumerate() {
            let call_id = format!("call_false_positive_{index}");
            let expected = canonical_json_string(&output);
            let result = convert_test_input(vec![
                test_function_call(&call_id),
                test_function_output(&call_id, output),
            ]);

            assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
            assert_eq!(result["messages"][1]["content"], expected);
        }
    }

    #[test]
    fn responses_request_to_chat_keeps_no_media_tool_output_bytes_stable() {
        let cases = [
            (Some(json!("plain text")), "plain text".to_string()),
            (
                Some(json!("{ \"z\": true, \"a\": [2, 1] }")),
                r#"{"a":[2,1],"z":true}"#.to_string(),
            ),
            (
                Some(json!(["main.rs", "lib.rs"])),
                r#"["main.rs","lib.rs"]"#.to_string(),
            ),
            (
                Some(json!({"z": true, "a": [2, 1]})),
                r#"{"a":[2,1],"z":true}"#.to_string(),
            ),
            (Some(json!([])), "[]".to_string()),
            (None, String::new()),
        ];

        for (index, (output, expected)) in cases.into_iter().enumerate() {
            let call_id = format!("call_stable_{index}");
            let mut item = json!({
                "type": "function_call_output",
                "call_id": call_id
            });
            if let Some(output) = output {
                item["output"] = output;
            }
            let result = convert_test_input(vec![test_function_call(&call_id), item]);

            assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
            assert_eq!(result["messages"][1]["content"], expected);
        }

        for item in [
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_custom",
                "status": "completed",
                "output": {"text": "unchanged"}
            }),
            json!({
                "type": "tool_search_output",
                "call_id": "call_search",
                "status": "completed",
                "output": []
            }),
        ] {
            let expected = canonical_json_string(&item);
            let result = convert_test_input(vec![item]);
            assert_eq!(result["messages"][0]["content"], expected);
        }
    }

    #[test]
    fn responses_request_to_chat_merges_tool_call_batches_split_by_unknown_item_without_media() {
        // 未知 inert item 曾把同一回合的两个 tool_call 批次隔成两条 assistant；
        // 连续 assistant 合并后它们归并为单条消息（tool_calls 保序），
        // reasoning 取后续批次的真实思考而非占位符。
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            json!({"type": "future_metadata", "value": 1}),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "second batch reasoning"}]
            }),
            test_function_call("call_2"),
            test_function_output("call_1", json!("first result")),
            test_function_output("call_2", json!("second result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "tool"]);
        assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call_2");
        assert_eq!(messages[0]["reasoning_content"], "second batch reasoning");
    }

    #[test]
    fn responses_request_to_chat_coalesces_adjacent_commentary_with_tool_calls() {
        let mut call = test_function_call("call_1");
        call["reasoning_content"] = json!("need to update the file");

        let result = convert_test_input(vec![
            json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "need to update the file"}
                ]
            }),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Part 1 written. Appending sections 4-5."}
                ]
            }),
            call,
            test_function_output("call_1", json!("Success")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(
            messages[0]["content"],
            "Part 1 written. Appending sections 4-5."
        );
        let calls = messages[0]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to update the file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
    }

    #[test]
    fn responses_request_to_chat_deduplicates_repeated_call_reasoning_segments() {
        let mut call_1 = test_function_call("call_1");
        call_1["reasoning_content"] = json!("need to update the file");
        let mut call_2 = test_function_call("call_2");
        call_2["reasoning_content"] = json!("second section planning");

        let result = convert_test_input(vec![
            json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "need to update the file"}
                ]
            }),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Part 1 written. Appending sections 4-5."}
                ]
            }),
            call_1,
            call_2,
            test_function_output("call_1", json!("Success 1")),
            test_function_output("call_2", json!("Success 2")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "tool"]);
        assert_eq!(
            messages[0]["reasoning_content"],
            "need to update the file\n\nsecond section planning"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_user_boundary_before_tool_call_turn() {
        let result = convert_test_input(vec![
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Done for now."}
                ]
            }),
            json!({
                "type": "message",
                "role": "user",
                "content": "Continue with the next file."
            }),
            test_function_call("call_next"),
            test_function_output("call_next", json!("Next result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "user", "assistant", "tool"]
        );
        assert!(messages[0].get("tool_calls").is_none());
        assert_eq!(messages[0]["content"], "Done for now.");
        assert_eq!(messages[2]["content"], Value::Null);
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_next");
    }

    #[test]
    fn responses_request_to_chat_coalesces_when_reasoning_sits_between_commentary_and_call() {
        let mut call = test_function_call("call_1");
        call["reasoning_content"] = json!("need to update the file");

        let result = convert_test_input(vec![
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Part 1 written. Appending sections 4-5."}
                ]
            }),
            json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "need to update the file"}
                ]
            }),
            call,
            test_function_output("call_1", json!("Success")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(
            messages[0]["content"],
            "Part 1 written. Appending sections 4-5."
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to update the file");
    }

    #[test]
    fn responses_request_to_chat_backfills_reasoning_placeholder_for_coalesced_call() {
        let result = convert_test_input(vec![
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Running the build now."}
                ]
            }),
            test_function_call("call_build"),
            test_function_output("call_build", json!("Build succeeded")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(messages[0]["content"], "Running the build now.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_build");
        assert_eq!(messages[0]["reasoning_content"], "tool call");
    }

    #[test]
    fn responses_request_to_chat_coalesces_custom_tool_call_with_commentary() {
        let input = json!({
            "model": "kimi-k3",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch to files."
            }],
            "input": [
                json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "Applying the next patch."}
                    ]
                }),
                json!({
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "call_id": "call_patch",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch"
                }),
                json!({
                    "type": "custom_tool_call_output",
                    "call_id": "call_patch",
                    "output": {"text": "Success"}
                })
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(messages[0]["content"], "Applying the next patch.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_patch");
        assert_eq!(messages[1]["tool_call_id"], "call_patch");
    }

    #[test]
    fn responses_request_to_chat_keeps_media_before_coalesced_commentary_tool_call() {
        let data_url = large_test_image_data_url();
        let result = convert_test_input(vec![
            test_function_call("call_media"),
            test_function_output(
                "call_media",
                json!({
                    "content": [{
                        "type": "input_image",
                        "image_url": data_url
                    }]
                }),
            ),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Viewing the image now."}
                ]
            }),
            test_function_call("call_next"),
            test_function_output("call_next", json!("Next result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_media");
        let media_content = messages[2]["content"].as_array().unwrap();
        assert!(media_content.iter().any(|part| part
            .get("image_url")
            .and_then(|value| value.get("url"))
            .and_then(Value::as_str)
            .is_some_and(|url| url == &data_url)));
        assert_eq!(messages[3]["content"], "Viewing the image now.");
        assert_eq!(messages[3]["tool_calls"][0]["id"], "call_next");
        assert_eq!(messages[4]["tool_call_id"], "call_next");
    }

    #[test]
    fn responses_request_to_chat_multi_round_history_has_no_text_only_assistant_turns() {
        let mut items = vec![json!({
            "type": "message",
            "role": "user",
            "content": "Fix the failing build."
        })];
        for index in 1..=3 {
            let call_id = format!("call_round_{index}");
            items.push(json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": format!("round {index} reasoning")}
                ]
            }));
            items.push(json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": format!("Step {index}: checking the logs.")}
                ]
            }));
            let mut call = test_function_call(&call_id);
            call["reasoning_content"] = json!(format!("round {index} reasoning"));
            items.push(call);
            items.push(test_function_output(
                &call_id,
                json!(format!("round {index} result")),
            ));
        }
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "output_text", "text": "Build fixed."}
            ]
        }));

        let result = convert_test_input(items);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec![
                "user",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant"
            ]
        );
        for (index, message) in messages.iter().enumerate() {
            if message["role"] == "assistant" && index + 1 < messages.len() {
                assert!(
                    message["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty()),
                    "assistant at index {index} must carry tool calls"
                );
            }
        }
        assert_eq!(messages[1]["content"], "Step 1: checking the logs.");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_round_1");
        assert_eq!(messages[1]["reasoning_content"], "round 1 reasoning");
        assert_eq!(messages[7]["content"], "Build fixed.");
        assert!(messages[7].get("tool_calls").is_none());
    }

    #[test]
    fn responses_request_to_chat_clamps_only_residual_base64ish_strings() {
        let data_url = large_test_image_data_url();
        let long_text = format!("{}end", "ordinary OCR text with spaces. ".repeat(3_500));
        let residual_base64 = "A".repeat(20_000);
        let encoded_output = json!([
            {"type": "input_image", "image_url": data_url.clone()},
            {"type": "text", "text": long_text.clone()},
            {"type": "video", "data": residual_base64}
        ])
        .to_string();
        let result = convert_test_input(vec![
            test_function_call("call_clamp"),
            test_function_output("call_clamp", json!(encoded_output)),
        ]);
        let tool_content_text = result["messages"][1]["content"].as_str().unwrap();
        let tool_content: Value = serde_json::from_str(tool_content_text).unwrap();

        assert_eq!(tool_content[1]["text"], long_text);
        assert!(tool_content[2]["data"]
            .as_str()
            .unwrap()
            .starts_with("[cc-switch: omitted 20000 bytes]"));
        assert!(!tool_content_text.contains(&data_url));
        assert!(!tool_content_text.contains("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
    }

    #[test]
    fn responses_request_to_chat_media_conversion_is_deterministic() {
        let input = json!({
            "model": "kimi-k3",
            "input": [
                test_function_call("call_repeat"),
                test_function_output(
                    "call_repeat",
                    json!({
                        "content": [{
                            "type": "input_image",
                            "image_url": large_test_image_data_url()
                        }]
                    })
                )
            ]
        });

        let first = responses_to_chat_completions(input.clone()).unwrap();
        let second = responses_to_chat_completions(input).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn chat_usage_to_responses_includes_required_input_token_details() {
        let usage = json!({
            "prompt_tokens": 13,
            "completion_tokens": 245,
            "total_tokens": 258,
            "prompt_tokens_details": { "cached_tokens": 0 }
        });

        let converted = chat_usage_to_responses_usage(Some(&usage));
        assert_eq!(
            converted["input_tokens_details"],
            json!({ "cached_tokens": 0 })
        );

        let fallback = chat_usage_to_responses_usage(None);
        assert_eq!(
            fallback["input_tokens_details"],
            json!({ "cached_tokens": 0 })
        );
    }

    #[test]
    fn chat_usage_to_responses_resolves_cache_read_precedence() {
        let direct_cache_usage = json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "prompt_tokens_details": { "cached_tokens": 0 },
            "cache_read_input_tokens": 40
        });
        let converted = chat_usage_to_responses_usage(Some(&direct_cache_usage));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 40);
        assert_eq!(converted["cache_read_input_tokens"], 40);

        let direct_zero = json!({
            "prompt_tokens_details": { "cached_tokens": 12 },
            "cache_read_input_tokens": 0
        });
        let converted = chat_usage_to_responses_usage(Some(&direct_zero));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(converted["cache_read_input_tokens"], 0);

        let invalid_direct = json!({
            "prompt_tokens_details": { "cached_tokens": 12 },
            "cache_read_input_tokens": "invalid"
        });
        let converted = chat_usage_to_responses_usage(Some(&invalid_direct));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 12);
        assert!(converted.get("cache_read_input_tokens").is_none());

        let invalid_prompt_details = json!({
            "prompt_tokens_details": { "cached_tokens": "invalid" },
            "input_tokens_details": { "cached_tokens": 7 }
        });
        let converted = chat_usage_to_responses_usage(Some(&invalid_prompt_details));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 7);
    }

    #[test]
    fn chat_response_to_responses_maps_text_tool_calls_and_usage() {
        let input = json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "I should check the weather before answering.",
                    "content": "Let me check.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Tokyo\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 2}
            }
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["id"], "resp_chatcmpl_1");
        assert_eq!(result["status"], "completed");
        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should check the weather before answering."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["content"][0]["text"], "Let me check.");
        assert_eq!(result["output"][2]["type"], "function_call");
        assert_eq!(result["output"][2]["call_id"], "call_1");
        assert_eq!(
            result["output"][2]["reasoning_content"],
            "I should check the weather before answering."
        );
        assert_eq!(result["usage"]["input_tokens"], 10);
        assert_eq!(result["usage"]["output_tokens"], 5);
        assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 3);
        assert_eq!(
            result["usage"]["input_tokens_details"]["cache_write_tokens"],
            2
        );
    }

    #[test]
    fn chat_response_to_responses_restores_loaded_namespace_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_tool_search_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__codex_apps__gmail",
                    "description": "Find and reference emails from your inbox.",
                    "tools": [{
                        "type": "function",
                        "name": "_search_emails",
                        "description": "Search Gmail for emails matching a query.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string"},
                                "label_ids": {"type": "array", "items": {"type": "string"}},
                                "max_results": {"type": "integer"}
                            }
                        }
                    }]
                }]
            }]
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_gmail",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_gmail",
                        "type": "function",
                        "function": {
                            "name": "mcp__codex_apps__gmail___search_emails",
                            "arguments": "{\"query\":\"-in:spam -in:trash\",\"label_ids\":[\"UNREAD\"],\"max_results\":5}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["call_id"], "call_gmail");
        assert_eq!(result["output"][0]["namespace"], "mcp__codex_apps__gmail");
        assert_eq!(result["output"][0]["name"], "_search_emails");
        assert_eq!(
            result["output"][0]["arguments"],
            r#"{"label_ids":["UNREAD"],"max_results":5,"query":"-in:spam -in:trash"}"#
        );
    }

    #[test]
    fn chat_response_to_responses_restores_tool_search_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": "Find tools."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_tool_search",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_tool_search_1",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"Gmail search emails\",\"limit\":10}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "tool_search_call");
        assert_eq!(result["output"][0]["call_id"], "call_tool_search_1");
        assert_eq!(result["output"][0]["execution"], "client");
        assert_eq!(
            result["output"][0]["arguments"]["query"],
            "Gmail search emails"
        );
        assert_eq!(result["output"][0]["arguments"]["limit"], 10);
    }

    #[test]
    fn chat_response_to_responses_restores_custom_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "input": "Patch it."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_custom",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "custom_tool_call");
        assert_eq!(result["output"][0]["id"], "ctc_call_patch");
        assert_eq!(result["output"][0]["call_id"], "call_patch");
        assert_eq!(result["output"][0]["name"], "apply_patch");
        assert_eq!(
            result["output"][0]["input"],
            "*** Begin Patch\n*** End Patch"
        );
    }

    /// #4341（非流式路径）：丢弃后一个工具调用都不剩时，必须如实报错，
    /// 而不是返回一个 Codex 会当成正常完成的空壳回合。
    #[test]
    fn chat_response_with_only_unnamed_tool_call_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_drop",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "让我继续处理这个文件",
                    "tool_calls": [{
                        "id": "call_bad",
                        "type": "function",
                        "function": {"arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("without a function name"));
    }

    /// 只要还剩下一个合法工具调用，Codex 本来就会继续，行为保持不变。
    #[test]
    fn chat_response_keeps_valid_tool_call_beside_unnamed_one() {
        let chat = json!({
            "id": "chatcmpl_mixed",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        {"id": "call_bad", "type": "function", "function": {"arguments": "{}"}},
                        {
                            "id": "call_good",
                            "type": "function",
                            "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        let output = result["output"].as_array().unwrap();

        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["name"], "exec_command");
        assert_eq!(output[0]["call_id"], "call_good");
        assert_eq!(result["status"], "completed");
    }

    /// legacy `function_call` 形态同样受判据保护。
    #[test]
    fn chat_response_with_unnamed_legacy_function_call_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_legacy",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "function_call": {"id": "call_legacy", "arguments": "{}"}
                },
                "finish_reason": "function_call"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
    }

    /// `finish_reason=length` 是截断，不是"上游发了畸形数据"——归因必须保持
    /// incomplete，不能报成 tool_call_dropped。
    #[test]
    fn chat_response_truncated_stays_incomplete_instead_of_error() {
        let chat = json!({
            "id": "chatcmpl_trunc",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "我来看看",
                    "tool_calls": [{
                        "id": "call_cut",
                        "type": "function",
                        "function": {"arguments": "{\"pa"}
                    }]
                },
                "finish_reason": "length"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    /// 纯空白函数名必须与空名同等对待，否则会伪装成"本回合还有工具调用"。
    #[test]
    fn chat_response_whitespace_only_tool_name_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_ws",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_ws",
                        "type": "function",
                        "function": {"name": "   ", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
    }

    /// 纯文本回合（从未出现工具调用）不受判据影响。
    #[test]
    fn chat_response_text_only_still_completes() {
        let chat = json!({
            "id": "chatcmpl_text",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {"role": "assistant", "content": "完成了"},
                "finish_reason": "stop"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "completed");
    }

    #[test]
    fn chat_response_to_responses_canonicalizes_json_string_tool_arguments() {
        let input = json!({
            "id": "chatcmpl_args",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "lookup",
                            "arguments": "{ \"b\": 2, \"a\": 1 }"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["arguments"], r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn chat_response_to_responses_splits_inline_think_content() {
        let input = json!({
            "id": "chatcmpl_think",
            "object": "chat.completion",
            "created": 123,
            "model": "MiniMax-M2.7",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<think>\nI should answer with pong.\n</think>\n\npong"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 20,
                "total_tokens": 30,
                "completion_tokens_details": {"reasoning_tokens": 18}
            }
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should answer with pong."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["content"][0]["text"], "pong");
        assert_eq!(
            result["usage"]["output_tokens_details"]["reasoning_tokens"],
            18
        );
    }

    #[test]
    fn chat_response_length_maps_to_incomplete_response() {
        let input = json!({
            "id": "chatcmpl_2",
            "model": "gpt-5.4",
            "choices": [{
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "length"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_standard_openai_shape() {
        let input = json!({
            "error": {
                "message": "Invalid API key",
                "type": "invalid_request_error",
                "code": "invalid_api_key",
                "param": "api_key"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Invalid API key");
        assert_eq!(result["error"]["type"], "invalid_request_error");
        assert_eq!(result["error"]["code"], "invalid_api_key");
        assert_eq!(result["error"]["param"], "api_key");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_minimax_base_resp() {
        // MiniMax 把错误塞在 base_resp 里，code 是数字而不是字符串
        let input = json!({
            "base_resp": {
                "status_code": 2013,
                "status_msg": "invalid params, chat content has invalid message role: system"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(
            result["error"]["message"],
            "invalid params, chat content has invalid message role: system"
        );
        assert_eq!(result["error"]["code"], 2013);
        // type 没有显式给出，应该回落到 upstream_error
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_error_to_response_error_handles_plain_text_body() {
        let input = json!("Upstream timeout");

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Upstream timeout");
        assert_eq!(result["error"]["type"], "upstream_error");
        assert!(result["error"]["code"].is_null());
        assert!(result["error"]["param"].is_null());
    }

    #[test]
    fn chat_error_to_response_error_handles_missing_body() {
        let result = chat_error_to_response_error(None);

        assert_eq!(
            result["error"]["message"],
            "Upstream returned an empty error response"
        );
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_error_to_response_error_falls_back_to_detail_field() {
        // 部分中转把错误塞在顶层 detail 字段（OpenAI 兼容层常见）
        let input = json!({
            "detail": "rate limit exceeded"
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "rate limit exceeded");
        assert_eq!(result["error"]["type"], "upstream_error");
    }
    // Regression tests for tool_choice without tools guard
    // https://github.com/farion1231/cc-switch/issues/3557

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_no_tools() {
        // When tools is absent from the request, tool_choice must be dropped
        // to avoid 503/400 from strict OpenAI-compatible upstreams.
        let input = json!({
            "model": "qwen3-7-max",
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert_eq!(result["model"], "qwen3-7-max");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_tools_empty_array() {
        // When tools is an empty array, tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is empty"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when input tools was empty"
        );
    }

    #[test]
    fn responses_request_to_chat_drops_parallel_tool_calls_when_no_tools() {
        // parallel_tool_calls must also be dropped when tools is absent,
        // as it is part of EXTRA_CHAT_PASSTHROUGH_FIELDS.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped"
        );
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be dropped"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_all_tools_filtered() {
        // When all tools are filtered out (e.g., missing name), tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [
                {"type": "function"}
            ],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when all tools filtered"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when all filtered"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_when_tools_present() {
        // When tools is present and non-empty, tool_choice must be preserved.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tools present"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result.get("parallel_tool_calls").is_some(),
            "parallel_tool_calls should be kept"
        );
        assert_eq!(result["parallel_tool_calls"], true);
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_function_when_tools_present() {
        // When tools is present, function-type tool_choice must be preserved and mapped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept"
        );
        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_no_tool_choice_no_tools_stays_clean() {
        // When neither tool_choice nor tools are present, the output should be clean.
        let input = json!({
            "model": "gpt-5.4",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be absent"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_choice_none_dropped_when_no_tools() {
        // Even tool_choice: "none" should be dropped when tools is absent,
        // because strict upstreams reject the combination regardless of value.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "none",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice 'none' should be dropped when no tools"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_search_output_provides_tools_keeps_tool_choice() {
        // When tool_search_output in input provides tools, tool_choice should be kept.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_ts_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "function",
                    "name": "search_docs",
                    "description": "Search documentation.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string"}
                        }
                    }
                }]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tool_search_output provides tools"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present from tool_search_output"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "search_docs");
    }

    #[test]
    fn responses_request_to_chat_additional_tools_provides_tools_and_skips_carrier() {
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "content": "must not leak into system",
                    "tools": [
                        { "type": "custom", "name": "exec", "description": "Run code." },
                        {
                            "type": "function",
                            "name": "wait",
                            "description": "Wait for a command.",
                            "parameters": { "type": "object", "properties": {} }
                        },
                        {
                            "type": "namespace",
                            "name": "agents",
                            "tools": [{
                                "type": "function",
                                "name": "delegate",
                                "parameters": { "type": "object", "properties": {} }
                            }]
                        }
                    ]
                },
                {
                    "type": "additional_tools",
                    "content": "must not leak into user messages",
                    "tools": [{
                        "type": "function",
                        "name": "request_user_input",
                        "parameters": { "type": "object", "properties": {} }
                    }]
                },
                { "type": "message", "role": "user", "content": "hi" }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tool_names: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
            .collect();

        assert_eq!(result["tool_choice"], "auto");
        assert!(tool_names.contains(&"exec"));
        assert!(tool_names.contains(&"wait"));
        assert!(tool_names.contains(&"agents__delegate"));
        assert!(tool_names.contains(&"request_user_input"));
        assert_eq!(result["messages"].as_array().unwrap().len(), 1);
        assert_eq!(result["messages"][0]["role"], "user");
        assert_eq!(result["messages"][0]["content"], "hi");
    }

    #[test]
    fn chat_response_to_responses_restores_custom_tool_from_additional_tools() {
        let request = json!({
            "model": "gpt-5.4",
            "input": [{
                "type": "additional_tools",
                "role": "developer",
                "tools": [{ "type": "custom", "name": "exec" }]
            }]
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_custom_from_additional",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_exec",
                        "type": "function",
                        "function": {
                            "name": "exec",
                            "arguments": "{\"input\":\"pwd\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "custom_tool_call");
        assert_eq!(result["output"][0]["id"], "ctc_call_exec");
        assert_eq!(result["output"][0]["name"], "exec");
        assert_eq!(result["output"][0]["input"], "pwd");
    }

    #[test]
    fn entry_sanitizes_dirty_chat_call_ids_into_hashed_item_ids() {
        assert_eq!(
            responses_item_id_from_call_id("fc_", "call_abc-123_"),
            "fc_call_abc-123_"
        );
        let dirty_call_id = "mcp__node_repl__js_高圆圆\nwait";
        assert_eq!(
            responses_item_id_from_call_id("fc_", dirty_call_id),
            format!("fc_ccswitch_{}", short_sha256_hex(dirty_call_id.as_bytes()))
        );
    }

    #[test]
    fn entry_hashes_overlong_item_ids_including_the_type_prefix() {
        // Real Sites call from the failed replay: 76-byte call_id, 79-byte item ID.
        let sites_call_id =
            "mcp__codex_apps__sites___create_source_reposit__2d2203d9d5813052_55_4706f448";
        for prefix in ["fc_", "ctc_"] {
            let at_limit = "a".repeat(RESPONSES_ID_MAX_LEN - prefix.len());
            assert_eq!(
                responses_item_id_from_call_id(prefix, &at_limit),
                format!("{prefix}{at_limit}")
            );
            for call_id in [format!("{at_limit}a"), sites_call_id.to_string()] {
                let id = responses_item_id_from_call_id(prefix, &call_id);
                assert_eq!(id, normalized_responses_item_id(prefix, &call_id));
                assert!(id.len() <= RESPONSES_ID_MAX_LEN);
            }
        }
    }

    #[test]
    fn replay_normalizers_hash_overlong_sites_item_ids_preserving_tool_pairing() {
        let call_id =
            "mcp__codex_apps__sites___create_source_reposit__2d2203d9d5813052_55_4706f448";
        let source_id = format!("fc_{call_id}");
        let at_limit = format!("msg_{}", "a".repeat(60));
        let original = json!({"input": [
            {"type": "function_call", "id": source_id, "call_id": call_id,
             "name": "create_source_repository_write_credential", "arguments": "{}"},
            {"type": "function_call_output", "id": "fco_sites", "call_id": call_id,
             "output": "completed"},
            {"type": "message", "id": at_limit, "role": "user", "content": []}
        ]});
        for normalize in [
            normalize_replayed_item_ids_for_responses_upstream,
            normalize_official_replayed_item_ids_for_responses_upstream,
        ] {
            let mut body = original.clone();
            assert_eq!(normalize(&mut body), 3);
            let mut expected = original.clone();
            expected["input"][0]["id"] = json!(normalized_responses_item_id("fc_", &source_id));
            let normalized_call_id =
                format!("call_ccswitch_{}", short_sha256_hex(call_id.as_bytes()));
            expected["input"][0]["call_id"] = json!(normalized_call_id);
            expected["input"][1]["call_id"] = json!(normalized_call_id);
            assert_eq!(body, expected);
            assert_eq!(normalize(&mut body), 0);
        }
    }

    #[test]
    fn response_output_normalizer_hashes_overlong_prefix_correct_item_ids() {
        let source_id = format!("msg_{}", "a".repeat(61));
        let mut body = json!({"output": [
            {"type": "message", "id": source_id, "role": "assistant", "content": []}
        ]});
        assert_eq!(normalize_response_output_item_ids(&mut body), 1);
        assert_eq!(
            body["output"][0]["id"],
            normalized_responses_item_id("msg_", &source_id)
        );
        assert_eq!(normalize_response_output_item_ids(&mut body), 0);
    }

    #[test]
    fn replay_normalizer_rewrites_prefix_correct_but_charset_dirty_ids() {
        let dirty_id = "fc_mcp__node_repl__js_高圆圆\nwait";
        let mut body = json!({
            "input": [
                {
                    "type": "function_call",
                    "id": dirty_id,
                    "call_id": "mcp__node_repl__js_高圆圆\nwait",
                    "name": "js",
                    "arguments": "{}"
                },
                {
                    "type": "function_call",
                    "id": "fc_clean_call",
                    "call_id": "clean_call",
                    "name": "js",
                    "arguments": "{}"
                }
            ]
        });

        assert_eq!(
            normalize_replayed_item_ids_for_responses_upstream(&mut body),
            1
        );
        assert_eq!(
            body["input"][0]["id"],
            format!("fc_ccswitch_{}", short_sha256_hex(dirty_id.as_bytes()))
        );
        assert_eq!(body["input"][1]["id"], "fc_clean_call");
    }

    #[test]
    fn review_reasoning_model_limits_and_content_filter_status() {
        for model in ["gpt-5.4", "openai/o3", "o4-mini"] {
            let out = responses_to_chat_completions(
                json!({"model":model,"max_output_tokens":123,"input":"hi"}),
            )
            .unwrap();
            assert_eq!(out["max_completion_tokens"], 123);
            assert!(out.get("max_tokens").is_none());
        }
        let out=chat_completion_to_response(json!({"id":"", "choices":[{"message":{"refusal":"no"},"finish_reason":"content_filter"}]})).unwrap();
        assert_eq!(out["id"], "resp_ccswitch");
        assert_eq!(out["status"], "incomplete");
        assert_eq!(out["incomplete_details"]["reason"], "content_filter");
    }

    #[test]
    fn review_native_output_id_decisions_survive_late_ciphertext_and_reused_ids() {
        let mut state = ResponseOutputIdNormalizationState::default();
        let mut added = json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"raw"}});
        normalize_response_output_id_sse_event(&mut added, &mut state);
        let id = added["item"]["id"].clone();
        let mut done = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"raw","encrypted_content":"opaque"}});
        normalize_response_output_id_sse_event(&mut done, &mut state);
        assert_eq!(done["item"]["id"], id);
        let mut completed = json!({"type":"response.completed","response":{"output":[{"type":"reasoning","id":"raw","encrypted_content":"opaque"},{"type":"message","id":"raw","content":[]},{"type":"message","id":""}]}});
        normalize_response_output_id_sse_event(&mut completed, &mut state);
        assert_eq!(completed["response"]["output"][0]["id"], id);
        assert_ne!(completed["response"]["output"][1]["id"], id);
        assert_eq!(completed["response"]["output"][2]["id"], "");
        let mut reused = json!({"output":[{"type":"message","id":"msg_same"},{"type":"message","id":"msg_same"}]});
        normalize_response_output_item_ids(&mut reused);
        assert_ne!(reused["output"][0]["id"], reused["output"][1]["id"]);
    }

    #[test]
    fn command_sessions_change_keeps_chat_prefix_identical() {
        let convert = |sessions: &str| {
            responses_to_chat_completions(json!({
                "instructions":"stable instructions",
                "input":[{"role":"developer","content":"head policy"},
                    {"role":"user","content":"question"},{"role":"assistant","content":"answer"},
                    {"role":"developer","content":sessions}]
            }))
            .unwrap()
        };
        let first = convert("<command_sessions>running 123</command_sessions>");
        let next = convert("<command_sessions>none</command_sessions>");
        assert_eq!(
            &first["messages"].as_array().unwrap()[..3],
            &next["messages"].as_array().unwrap()[..3]
        );
        assert_eq!(next["messages"][3]["role"], "user");
        assert_eq!(
            next["messages"][3]["content"],
            "<command_sessions>none</command_sessions>"
        );
    }
}
