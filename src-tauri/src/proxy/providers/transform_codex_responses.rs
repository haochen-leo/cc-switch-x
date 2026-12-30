//! Codex native Responses protocol adaptation.
//!
//! OpenAI's Codex backend accepts a private superset of the public Responses
//! protocol. Third-party native Responses endpoints generally implement only
//! a subset, so request lowering and response restoration must be treated as
//! one attempt-scoped transform instead of being recomputed later by handlers.

use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
};

use bytes::Bytes;
use futures::Stream;
use serde_json::{json, Value};

use super::{
    codex_native_responses_uses_openai_private_contract,
    provider_needs_responses_apply_patch_bridge, provider_needs_responses_namespace_flatten,
    provider_needs_responses_tool_search_bridge, provider_needs_xai_responses_sanitize,
    transform_codex_anthropic, transform_codex_apply_patch, transform_codex_chat,
    transform_codex_responses_namespace::{self, NamespacedName},
    transform_codex_responses_think, transform_codex_responses_toolsearch,
    transform_codex_responses_xai_sanitize,
};
use crate::{provider::Provider, proxy::error::ProxyError};

pub(crate) type ResponseByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponsesDialect {
    OpenAiPrivateContract,
    ThirdPartyStandard,
    XaiStrict,
}

/// Leading bytes of reasoning ciphertext minted by OpenAI: a Fernet token
/// (version byte 0x80 + zero high timestamp bytes). Empirical format, not a
/// documented contract.
const OPENAI_REASONING_CIPHERTEXT_PREFIX: &str = "gAAAAA";

#[derive(Debug, Clone)]
struct TransformPolicy {
    namespace_flatten: bool,
    apply_patch_bridge: bool,
    tool_search_bridge: bool,
    xai_sanitize: bool,
    normalize_response_output_item_ids: bool,
    adapt_automation_update_schema: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct TransformContext {
    pub(crate) dialect: ResponsesDialect,
    pub(crate) provider_id: String,
    pub(crate) upstream_model: Option<String>,
    restore_map: HashMap<String, NamespacedName>,
    xai_allowed_models: HashSet<String>,
    policy: TransformPolicy,
}

#[derive(Debug)]
pub(crate) struct PreparedRequest {
    pub(crate) body: Value,
    pub(crate) context: TransformContext,
}

#[derive(Debug)]
pub(crate) struct FinalizedRequest {
    pub(crate) body: Value,
    pub(crate) context: TransformContext,
}

pub(crate) fn prepare_request(
    mut body: Value,
    provider: &Provider,
    upstream_model: Option<&str>,
) -> Result<PreparedRequest, ProxyError> {
    let private_contract =
        codex_native_responses_uses_openai_private_contract(provider, upstream_model);
    let xai_sanitize = provider_needs_xai_responses_sanitize(provider);
    let dialect = if private_contract {
        ResponsesDialect::OpenAiPrivateContract
    } else if xai_sanitize {
        ResponsesDialect::XaiStrict
    } else {
        ResponsesDialect::ThirdPartyStandard
    };
    let policy = TransformPolicy {
        namespace_flatten: provider_needs_responses_namespace_flatten(provider),
        apply_patch_bridge: provider_needs_responses_apply_patch_bridge(provider, upstream_model),
        tool_search_bridge: provider_needs_responses_tool_search_bridge(provider, upstream_model),
        xai_sanitize,
        normalize_response_output_item_ids: !private_contract,
        adapt_automation_update_schema: !private_contract,
    };
    let mut context = TransformContext {
        dialect,
        provider_id: provider.id.clone(),
        upstream_model: upstream_model.map(str::to_string),
        restore_map: HashMap::new(),
        xai_allowed_models: transform_codex_responses_xai_sanitize::collect_xai_catalog_model_ids(
            &provider.settings_config,
        ),
        policy,
    };

    apply_request_transforms(&mut body, &mut context)?;
    Ok(PreparedRequest { body, context })
}

/// Re-apply idempotent provider-bound invariants after body overrides.
///
/// Overrides are intentionally authoritative, but they may replace `tools` or
/// `input`. Re-running the native Responses lowering here ensures the final
/// outbound body and the response restore context still describe the same
/// successful provider attempt.
pub(crate) fn finalize_request(
    mut context: TransformContext,
    mut final_body: Value,
) -> Result<FinalizedRequest, ProxyError> {
    apply_request_transforms(&mut final_body, &mut context)?;
    if context.policy.adapt_automation_update_schema {
        let changed = adapt_automation_update_function_schema(&mut final_body);
        if changed > 0 {
            log::debug!(
                "[Codex] Adapted {changed} automation_update tool schema(s) for native Responses upstream (provider={})",
                context.provider_id
            );
        }
    }
    context.upstream_model = final_body
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .or(context.upstream_model);
    Ok(FinalizedRequest {
        body: final_body,
        context,
    })
}

/// 为准备阶段和 body override 后的最终阶段执行同一组请求转换。
///
/// xAI 的工具提升必须先于公共工具转换，严格清理必须后于公共工具转换；
/// 两阶段共用同一个入口，避免最终请求与本次尝试的响应恢复映射脱节。
fn apply_request_transforms(
    body: &mut Value,
    context: &mut TransformContext,
) -> Result<(), ProxyError> {
    if context.dialect != ResponsesDialect::OpenAiPrivateContract {
        crate::proxy::handler_context::prepare_codex_local_compaction_request(body, true);
    }

    // 公共工具转换仍由主链路统一执行。xAI 入口先提升 carrier，再调用此步骤，
    // 从而保留合并去重、名称冲突报错和 apply_patch 桥接的既有先后顺序。
    let mut prepare_tools = |body: &mut Value| {
        extend_restore_map(body, &mut context.restore_map, &context.policy);
        let mut changed = false;
        if context.policy.namespace_flatten {
            changed |= transform_codex_responses_namespace::flatten_request_namespaces(body)?;
        }
        if context.policy.apply_patch_bridge {
            changed |=
                transform_codex_apply_patch::bridge_request_apply_patch_custom_to_function(body);
        }
        Ok(changed)
    };
    if context.policy.xai_sanitize {
        transform_codex_responses_xai_sanitize::apply_xai_native_responses_request_compat(
            body,
            &context.provider_id,
            context.upstream_model.as_deref(),
            &context.xai_allowed_models,
            prepare_tools,
        )?;
    } else {
        prepare_tools(body)?;
        if context.policy.tool_search_bridge {
            transform_codex_responses_toolsearch::materialize_tool_search_declaration(body);
            transform_codex_responses_toolsearch::promote_tool_search_output_tools(body);
        }
    }

    transform_codex_anthropic::sanitize_anthropic_reasoning_envelopes_for_native_responses(body);
    // Must run before ID normalization: items that lose their ciphertext fall
    // back to the plain-reasoning ID policy of the target dialect.
    if context.dialect == ResponsesDialect::OpenAiPrivateContract {
        let changed = strip_non_openai_reasoning_ciphertext(body);
        if changed > 0 {
            log::debug!(
                "[Codex] Stripped {changed} non-OpenAI reasoning ciphertext item(s) (provider={})",
                context.provider_id
            );
        }
        transform_codex_chat::normalize_official_replayed_item_ids_for_responses_upstream(body);
    } else {
        transform_codex_chat::normalize_replayed_item_ids_for_responses_upstream(body);
    }
    Ok(())
}

/// 在工具声明被展平或工具搜索结果被提升前累积本次尝试的响应恢复映射。
///
/// xAI carrier 已先合并到 tools，此时即可完整记录其中的 namespace；finalize
/// 保留 prepare 已记录的映射，并补充 override 新引入的工具，重复扩展是幂等的。
/// 普通原生 Responses 不恢复 namespace，工具搜索桥接单独记录其发现的工具。
fn extend_restore_map(
    body: &Value,
    restore_map: &mut HashMap<String, NamespacedName>,
    policy: &TransformPolicy,
) {
    if policy.namespace_flatten {
        restore_map.extend(transform_codex_responses_namespace::namespace_restore_map(
            body,
        ));
    }
    if policy.tool_search_bridge {
        restore_map
            .extend(transform_codex_responses_toolsearch::tool_search_namespace_restore_map(body));
    }
}

pub(crate) fn transform_response(body: &mut Value, context: &TransformContext) {
    if context.policy.apply_patch_bridge {
        transform_codex_apply_patch::restore_response_apply_patch_function_calls(body);
    }
    // Rewrite the item kind first: tool_search_call IDs use tsc_, not fc_.
    if context.policy.tool_search_bridge {
        transform_codex_responses_toolsearch::rewrite_tool_search_function_calls(body);
    }
    if context.policy.normalize_response_output_item_ids {
        transform_codex_chat::normalize_response_output_item_ids(body);
    }
    if !context.restore_map.is_empty() {
        transform_codex_responses_namespace::restore_response_namespaces(
            body,
            &context.restore_map,
        );
    }
    if context.policy.xai_sanitize {
        transform_codex_responses_xai_sanitize::normalize_xai_function_call_integer_arguments(body);
    }
    transform_codex_apply_patch::sanitize_response_apply_patch_inputs(body);
    if context.dialect != ResponsesDialect::OpenAiPrivateContract {
        transform_codex_responses_think::normalize_response(body);
    }
}

pub(crate) fn transform_response_stream(
    stream: ResponseByteStream,
    context: TransformContext,
) -> ResponseByteStream {
    let stream = if context.policy.apply_patch_bridge {
        Box::pin(
            transform_codex_apply_patch::create_apply_patch_function_restore_sse_stream(stream),
        ) as ResponseByteStream
    } else {
        stream
    };
    let stream = if context.policy.tool_search_bridge {
        Box::pin(transform_codex_responses_toolsearch::create_tool_search_call_sse_stream(stream))
            as ResponseByteStream
    } else {
        stream
    };
    let stream = if context.policy.normalize_response_output_item_ids {
        Box::pin(transform_codex_chat::create_response_output_id_normalize_sse_stream(stream))
            as ResponseByteStream
    } else {
        stream
    };
    let stream = if context.policy.xai_sanitize {
        Box::pin(
            transform_codex_responses_xai_sanitize::create_xai_native_responses_sse_stream(
                stream,
                context.restore_map,
            ),
        ) as ResponseByteStream
    } else if !context.restore_map.is_empty() {
        Box::pin(
            transform_codex_responses_namespace::create_namespace_restore_sse_stream(
                stream,
                context.restore_map,
            ),
        ) as ResponseByteStream
    } else {
        stream
    };
    let stream =
        Box::pin(transform_codex_apply_patch::create_apply_patch_input_sanitize_sse_stream(stream))
            as ResponseByteStream;
    if context.dialect == ResponsesDialect::OpenAiPrivateContract {
        stream
    } else {
        Box::pin(transform_codex_responses_think::normalize_stream(stream))
    }
}

/// Remove reasoning ciphertext not minted by OpenAI before a request reaches an
/// OpenAI private-contract upstream.
///
/// Scenario: a Codex thread answered by a third-party native Responses model
/// (e.g. Bailian Qwen4 summary + encrypted CoT) is continued on GPT. OpenAI
/// verifies every replayed blob and rejects foreign ones with 400
/// `invalid_encrypted_content`, so only the readable summary is kept; items
/// with no summary are dropped entirely. OpenAI's own ciphertext stays
/// byte-for-byte unchanged. Third-party targets are not touched: observed ones
/// ignore foreign blobs. Only the outbound copy is modified; the client history
/// file is untouched.
fn strip_non_openai_reasoning_ciphertext(body: &mut Value) -> usize {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };

    let mut changed = 0;
    input.retain_mut(|item| {
        let is_foreign = item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|value| {
                    !value.is_empty() && !value.starts_with(OPENAI_REASONING_CIPHERTEXT_PREFIX)
                });
        if !is_foreign {
            return true;
        }

        changed += 1;
        let has_summary = item
            .get("summary")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                })
            });
        if !has_summary {
            return false;
        }
        if let Some(object) = item.as_object_mut() {
            object.remove("encrypted_content");
        }
        true
    });
    changed
}

/// Codex Desktop declares `automation_update` with a recursive
/// `$defs`/`$ref`/`oneOf` schema generated from its Rust protocol types. The
/// official backend accepts that private shape, but third-party native
/// Responses models misread it (observed: the tool is called with empty or
/// wrong arguments). Replace only this tool's parameters with a hand
/// maintained flat schema covering every automation field; all other tool
/// schemas pass through untouched.
fn adapt_automation_update_function_schema(body: &mut Value) -> usize {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return 0;
    };
    adapt_automation_update_tools(tools)
}

fn adapt_automation_update_tools(tools: &mut [Value]) -> usize {
    let mut changed = 0;
    for tool in tools {
        if tool.get("type").and_then(Value::as_str) == Some("namespace") {
            let key = if tool.get("tools").is_some() {
                "tools"
            } else {
                "children"
            };
            if let Some(children) = tool.get_mut(key).and_then(Value::as_array_mut) {
                changed += adapt_automation_update_tools(children);
            }
            continue;
        }
        if tool.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        if name != "automation_update" && !name.ends_with("__automation_update") {
            continue;
        }
        let adapted = automation_update_flat_schema();
        if tool.get("parameters") != Some(&adapted)
            || tool.get("strict").and_then(Value::as_bool) == Some(true)
        {
            tool["parameters"] = adapted;
            // This partial-update schema deliberately has optional properties;
            // retaining strict:true would make it invalid on strict validators.
            tool["strict"] = json!(false);
            changed += 1;
        }
    }
    changed
}

fn automation_update_flat_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "description": "Automation id. Required for view, update, suggested_update and delete."
            },
            "mode": {
                "type": "string",
                "enum": [
                    "view",
                    "create",
                    "suggested_create",
                    "update",
                    "suggested_update",
                    "delete"
                ]
            },
            "name": {"type": "string"},
            "prompt": {"type": "string"},
            "rrule": {
                "type": "string",
                "description": "iCalendar RRULE schedule string, e.g. FREQ=DAILY;BYHOUR=9;BYMINUTE=0."
            },
            "status": {"type": "string", "enum": ["ACTIVE", "PAUSED"]},
            "kind": {"type": "string", "enum": ["cron", "heartbeat"]},
            "projectId": {"type": ["string", "null"]},
            "targetThreadId": {"type": ["string", "null"]},
            "destination": {"type": "string", "enum": ["local", "thread"]},
            "executionEnvironment": {"type": "string", "enum": ["local", "worktree"]},
            "localEnvironmentConfigPath": {"type": ["string", "null"]},
            "model": {"type": ["string", "null"]},
            "reasoningEffort": {"type": ["string", "null"]},
            "notificationPolicy": {"type": ["string", "null"]}
        },
        "required": ["mode"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, base_url: &str) -> Provider {
        Provider {
            id: id.to_string(),
            name: id.to_string(),
            settings_config: json!({"base_url": base_url}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: None,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    fn contains_key(value: &Value, target: &str) -> bool {
        match value {
            Value::Object(object) => {
                object.contains_key(target)
                    || object.values().any(|value| contains_key(value, target))
            }
            Value::Array(values) => values.iter().any(|value| contains_key(value, target)),
            _ => false,
        }
    }

    #[test]
    fn local_compaction_preserves_openai_tools_and_repairs_third_party_tools() {
        let body = json!({
            "model": "gpt-5.6-sol",
            "input": [
                {"type": "web_search_call", "id": "ws_1", "status": "completed"},
                {"type": "message", "id": "msg_1", "role": "user", "content": [
                    {"type": "input_text", "text": "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary."}
                ]}
            ],
            "tool_choice": "auto"
        });
        for upstream in [
            provider(
                crate::database::CODEX_OFFICIAL_PROVIDER_ID,
                "https://chatgpt.com/backend-api/codex",
            ),
            provider("gpt-relay", "https://relay.example/v1"),
        ] {
            let prepared = prepare_request(body.clone(), &upstream, Some("gpt-5.6-sol")).unwrap();
            assert!(prepared.body.get("tools").is_none());
            assert_eq!(prepared.body["tool_choice"], "auto");

            let finalized = finalize_request(prepared.context, prepared.body).unwrap();
            assert!(finalized.body.get("tools").is_none());
            assert_eq!(finalized.body["tool_choice"], "auto");
            assert_eq!(finalized.body["input"], body["input"]);
        }

        let mut third_party_body = body;
        third_party_body["model"] = json!("qwen3.8-max");
        let prepared = prepare_request(
            third_party_body,
            &provider(
                "dashscope-native",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ),
            Some("qwen3.8-max"),
        )
        .unwrap();
        assert_eq!(prepared.body["tools"], json!([{ "type": "web_search" }]));
        assert_eq!(prepared.body["tool_choice"], "auto");
        let expected = prepared.body.clone();
        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        assert_eq!(finalized.body, expected);
    }

    #[test]
    fn third_party_attempt_repairs_automation_output_and_adapts_schema() {
        let body = json!({
            "model": "qwen3.8-max",
            "input": [{
                "type": "function_call_output",
                "id": "fco_automation_update",
                "name": "automation_update",
                "namespace": "codex_app",
                "output": "{\"mode\":\"view\",\"id\":\"daily\"}"
            }],
            "tools": [{
                "type": "function",
                "name": "automation_update",
                "parameters": {
                    "oneOf": [{"$ref": "#/$defs/view"}],
                    "$defs": {
                        "view": {
                            "type": "object",
                            "properties": {"mode": {"const": "view"}},
                            "required": ["mode"]
                        }
                    }
                }
            }, {
                "type": "function",
                "name": "exec_command",
                "parameters": {
                    "type": "object",
                    "properties": {"cmd": {"type": "string"}},
                    "required": ["cmd"]
                }
            }]
        });
        let prepared = prepare_request(
            body,
            &provider(
                "dashscope-native",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ),
            Some("qwen3.8-max"),
        )
        .unwrap();

        assert_eq!(
            prepared.context.dialect,
            ResponsesDialect::ThirdPartyStandard
        );
        assert_eq!(prepared.body["input"].as_array().unwrap().len(), 2);
        assert_eq!(prepared.body["input"][0]["type"], "function_call");
        assert_eq!(
            prepared.body["input"][0]["call_id"],
            prepared.body["input"][1]["call_id"]
        );

        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        let parameters = &finalized.body["tools"][0]["parameters"];
        assert_eq!(parameters["type"], "object");
        for keyword in ["$defs", "$ref", "oneOf", "const"] {
            assert!(!contains_key(parameters, keyword), "left keyword {keyword}");
        }
        for field in [
            "mode",
            "id",
            "name",
            "prompt",
            "rrule",
            "status",
            "kind",
            "projectId",
            "targetThreadId",
            "destination",
            "executionEnvironment",
            "localEnvironmentConfigPath",
            "model",
            "reasoningEffort",
            "notificationPolicy",
        ] {
            assert!(
                parameters["properties"].get(field).is_some(),
                "dropped automation field {field}"
            );
        }
        assert_eq!(
            parameters["properties"]["mode"]["enum"],
            json!([
                "view",
                "create",
                "suggested_create",
                "update",
                "suggested_update",
                "delete"
            ])
        );

        // Other function tools must pass through untouched.
        assert_eq!(
            finalized.body["tools"][1]["parameters"],
            json!({
                "type": "object",
                "properties": {"cmd": {"type": "string"}},
                "required": ["cmd"]
            })
        );
    }

    #[test]
    fn dashscope_native_responses_preserves_namespace_tools() {
        let body = json!({
            "model": "deepseek-v4.1-flash-1017",
            "input": [{
                "type": "additional_tools",
                "role": "developer",
                "tools": [{
                    "type": "namespace",
                    "name": "agents",
                    "description": "Agent tools",
                    "tools": [{
                        "type": "function",
                        "name": "spawn_agent",
                        "parameters": {"type": "object", "properties": {}}
                    }]
                }]
            }, {"role": "user", "content": "hi"}],
            "tools": [{
                "type": "namespace",
                "name": "agents",
                "description": "Agent tools",
                "tools": [{
                    "type": "function",
                    "name": "spawn_agent",
                    "parameters": {"type": "object", "properties": {}}
                }]
            }]
        });
        let prepared = prepare_request(
            body,
            &provider(
                "dashscope-native",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ),
            Some("deepseek-v4.1-flash-1017"),
        )
        .unwrap();

        assert_eq!(prepared.body["tools"][0]["type"], "namespace");
        assert_eq!(prepared.body["tools"][0]["name"], "agents");
        assert_eq!(prepared.body["tools"][0]["tools"][0]["name"], "spawn_agent");
        assert_eq!(prepared.body["input"][0]["type"], "additional_tools");
        assert_eq!(prepared.body["input"][0]["tools"][0]["type"], "namespace");
        assert!(prepared.context.restore_map.is_empty());

        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        assert_eq!(finalized.body["tools"][0]["type"], "namespace");
        assert_eq!(finalized.body["tools"][0]["name"], "agents");
        assert_eq!(finalized.body["input"][0]["tools"][0]["type"], "namespace");
    }

    #[test]
    fn official_attempt_preserves_private_schema_and_standalone_output() {
        let body = json!({
            "model": "gpt-5.6-sol",
            "input": [{
                "type": "function_call_output",
                "id": "fco_automation_update",
                "name": "automation_update",
                "namespace": "codex_app",
                "output": "{}"
            }],
            "tools": [{
                "type": "function",
                "name": "automation_update",
                "parameters": {
                    "oneOf": [{"$ref": "#/$defs/view"}],
                    "$defs": {"view": {"type": "object"}}
                }
            }]
        });
        let prepared = prepare_request(
            body.clone(),
            &provider(
                crate::database::CODEX_OFFICIAL_PROVIDER_ID,
                "https://chatgpt.com/backend-api/codex",
            ),
            Some("gpt-5.6-sol"),
        )
        .unwrap();
        assert_eq!(
            prepared.context.dialect,
            ResponsesDialect::OpenAiPrivateContract
        );
        assert_eq!(prepared.body["input"].as_array().unwrap().len(), 1);
        assert!(prepared.body["input"][0].get("call_id").is_none());

        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        assert_eq!(
            finalized.body["tools"][0]["parameters"],
            body["tools"][0]["parameters"]
        );
    }

    #[test]
    fn gpt_named_relay_clears_plaintext_reasoning_but_other_models_keep_it() {
        let body = json!({
            "model": "gpt-6-sol",
            "input": [{
                "id": "rs_ccswitch_93dec832ac7bd8aa",
                "type": "reasoning",
                "summary": [],
                "content": [{"type": "reasoning_text", "text": "third-party reasoning"}],
                "encrypted_content": null
            }]
        });
        let relay = provider("gpt-relay", "https://relay.example/v1");

        let prepared = prepare_request(body.clone(), &relay, Some("gpt-6-sol")).unwrap();
        assert_eq!(
            prepared.context.dialect,
            ResponsesDialect::OpenAiPrivateContract
        );
        assert!(prepared.body["input"][0]["content"].is_null());
        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        assert!(finalized.body["input"][0]["content"].is_null());

        let other = prepare_request(body, &relay, Some("qwen3.8-max")).unwrap();
        assert_eq!(other.context.dialect, ResponsesDialect::ThirdPartyStandard);
        assert_eq!(
            other.body["input"][0]["content"][0]["type"],
            "reasoning_text"
        );
    }

    /// History from a thread that switched between Bailian Qwen4 and GPT.
    /// Prefixes match blobs captured from real upstream responses.
    fn mixed_ciphertext_history(model: &str) -> Value {
        json!({
            "model": model,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {
                    "id": "rs_8b96ef11-a15b-44ee-a20e-5b5559a7662c",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "qwen summary"}],
                    "encrypted_content": "RFNDMQEAAAAHqwen-blob"
                },
                {
                    "id": "rs_qwen_no_summary",
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": "RFNDMQEAAAAHqwen-blob-2"
                },
                {
                    "id": "rs_0123456789abcdef0123456789abcdef",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "gpt summary"}],
                    "encrypted_content": "gAAAAABpopenai-blob"
                },
                {
                    "id": "rs_unknown",
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": "opaque-unknown-family"
                }
            ]
        })
    }

    fn reasoning_ciphertexts(body: &Value) -> Vec<Option<String>> {
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["encrypted_content"].as_str().map(str::to_string))
            .collect()
    }

    #[test]
    fn openai_target_keeps_only_openai_ciphertext() {
        let official = provider(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID,
            "https://chatgpt.com/backend-api/codex",
        );
        let prepared = prepare_request(
            mixed_ciphertext_history("gpt-6.1-sol"),
            &official,
            Some("gpt-6.1-sol"),
        )
        .unwrap();
        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        let input = finalized.body["input"].as_array().unwrap();

        // Summary-less foreign items (Bailian and unknown) have nothing
        // portable and are dropped.
        assert_eq!(input.len(), 3);
        assert_eq!(
            reasoning_ciphertexts(&finalized.body),
            vec![None, Some("gAAAAABpopenai-blob".to_string())]
        );
        // The stripped item keeps its summary and follows the official
        // plain-reasoning policy (client-controlled identity removed).
        assert_eq!(input[1]["summary"][0]["text"], "qwen summary");
        assert!(input[1].get("id").is_none());
        assert_eq!(input[2]["id"], "rs_0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn third_party_targets_keep_all_ciphertext() {
        let targets = [
            (
                provider(
                    "dashscope-native",
                    "https://dashscope.aliyuncs.com/compatible-mode/v1",
                ),
                "qwen4-max",
            ),
            (
                provider("other-native", "https://responses.example/v1"),
                "some-model",
            ),
        ];
        for (target, model) in targets {
            let prepared =
                prepare_request(mixed_ciphertext_history(model), &target, Some(model)).unwrap();
            let finalized = finalize_request(prepared.context, prepared.body).unwrap();

            assert_eq!(
                reasoning_ciphertexts(&finalized.body),
                vec![
                    Some("RFNDMQEAAAAHqwen-blob".to_string()),
                    Some("RFNDMQEAAAAHqwen-blob-2".to_string()),
                    Some("gAAAAABpopenai-blob".to_string()),
                    Some("opaque-unknown-family".to_string()),
                ],
                "provider={}",
                target.id
            );
        }
    }

    #[test]
    fn review_xai_unknown_client_model_uses_configured_fallback_and_strict_dialect() {
        let mut p = provider("xai", "https://api.x.ai/v1");
        p.settings_config["api_format"] = json!("openai_responses");
        p.settings_config["model"] = json!("grok-4");
        let prepared = prepare_request(
            json!({"model":"gpt-5-mini","input":"hi"}),
            &p,
            Some("grok-4"),
        )
        .unwrap();
        assert_eq!(prepared.context.dialect, ResponsesDialect::XaiStrict);
        assert_eq!(prepared.body["model"], "grok-4");
    }

    #[tokio::test]
    async fn xai_single_entry_preserves_tool_order_overrides_and_response_restoration() {
        use futures::TryStreamExt;

        let mut p = provider("xai", "https://api.x.ai/v1");
        p.settings_config["api_format"] = json!("openai_responses");
        let patch = "*** Begin Patch\n*** End Patch";
        let prepared = prepare_request(
            json!({
                "model": "gpt-5.6-sol",
                "presence_penalty": 0.5,
                "prompt_cache_retention": "24h",
                "tools": [{"type": "namespace", "name": "agents", "tools": [
                    {"type": "function", "name": "spawn", "description": "original"}
                ]}],
                "input": [
                    {"type": "additional_tools", "tools": [
                        {"type": "namespace", "name": "agents", "tools": [
                            {"type": "function", "name": "spawn", "description": "replacement"},
                            {"type": "function", "name": "wait"}
                        ]},
                        {"type": "custom", "name": "apply_patch"}
                    ]},
                    {"type": "agent_message", "content": [
                        {"type": "encrypted_content", "encrypted_content": "task"}
                    ]},
                    {"type": "function_call", "namespace": "agents", "name": "wait",
                     "call_id": "call_wait", "arguments": "{}"},
                    {"type": "custom_tool_call", "name": "apply_patch",
                     "call_id": "call_patch", "input": patch},
                    {"type": "custom_tool_call_output", "call_id": "call_patch", "output": "ok"}
                ]
            }),
            &p,
            Some("grok-4.5"),
        )
        .unwrap();

        assert_eq!(prepared.body["model"], "grok-4.5");
        assert!(prepared.body.get("presence_penalty").is_none());
        assert!(prepared.body.get("prompt_cache_retention").is_none());
        assert_eq!(
            prepared.body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["agents__spawn", "agents__wait", "apply_patch"]
        );
        assert_eq!(prepared.body["tools"][0]["description"], "original");
        assert_eq!(prepared.body["tools"][2]["type"], "function");
        assert_eq!(prepared.body["input"].as_array().unwrap().len(), 4);
        assert_eq!(prepared.body["input"][0]["type"], "message");
        assert_eq!(prepared.body["input"][0]["content"][0]["text"], "task");
        assert_eq!(prepared.body["input"][1]["name"], "agents__wait");
        assert!(prepared.body["input"][1].get("namespace").is_none());
        assert_eq!(prepared.body["input"][2]["type"], "function_call");
        assert_eq!(prepared.body["input"][3]["type"], "function_call_output");
        let arguments: Value =
            serde_json::from_str(prepared.body["input"][2]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["input"], patch);

        let expected = prepared.body.clone();
        let finalized = finalize_request(prepared.context, prepared.body).unwrap();
        assert_eq!(finalized.body, expected);

        // 模拟现有 body override 入口替换 input/tools，验证 finalize 重走单入口，
        // 并同时保留旧映射、补齐新 carrier 的映射和 apply_patch 桥接。
        let mut overridden = finalized.body;
        overridden["model"] = json!("another-role-model");
        overridden["stop"] = json!(["\n"]);
        overridden["tools"] = json!([]);
        overridden["input"] = json!([
            {"type": "additional_tools", "tools": [
                {"type": "namespace", "name": "files", "tools": [
                    {"type": "function", "name": "read"}
                ]},
                {"type": "custom", "name": "apply_patch"}
            ]},
            {"type": "agent_message", "content": [{"type": "input_text", "text": "next"}]}
        ]);
        let finalized = finalize_request(finalized.context, overridden).unwrap();
        assert_eq!(finalized.body["model"], "grok-4.5");
        assert!(finalized.body.get("stop").is_none());
        assert_eq!(finalized.body["tools"][0]["name"], "files__read");
        assert_eq!(finalized.body["tools"][1]["type"], "function");
        assert_eq!(finalized.body["input"].as_array().unwrap().len(), 1);
        assert_eq!(finalized.body["input"][0]["type"], "message");
        assert_eq!(finalized.context.restore_map.len(), 3);

        let upstream_response = json!({"output": [
            {"type": "function_call", "name": "agents__wait", "call_id": "call_wait",
             "arguments": "{\"timeout_ms\":120000.0}"},
            {"type": "function_call", "name": "files__read", "call_id": "call_read", "arguments": "{}"},
            {"type": "function_call", "name": "apply_patch", "call_id": "call_patch",
             "arguments": json!({"input": patch}).to_string()}
        ]});
        let mut response = upstream_response.clone();
        transform_response(&mut response, &finalized.context);
        assert_eq!(response["output"][0]["namespace"], "agents");
        assert_eq!(response["output"][0]["name"], "wait");
        assert_eq!(
            response["output"][0]["arguments"],
            "{\"timeout_ms\":120000}"
        );
        assert_eq!(response["output"][1]["namespace"], "files");
        assert_eq!(response["output"][1]["name"], "read");
        assert_eq!(response["output"][2]["type"], "custom_tool_call");
        assert_eq!(response["output"][2]["input"], patch);

        let event = json!({"type": "response.completed", "response": upstream_response});
        let raw = format!("event: response.completed\ndata: {event}\n\n");
        let chunks = transform_response_stream(
            Box::pin(futures::stream::iter(vec![Ok(Bytes::from(raw))])),
            finalized.context,
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
        let sse = String::from_utf8(chunks.concat()).unwrap();
        let event: Value = serde_json::from_str(
            sse.lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(event["response"]["output"], response["output"]);
    }

    #[test]
    fn xai_single_entry_keeps_carrier_flat_name_collisions_as_errors() {
        let mut p = provider("xai", "https://api.x.ai/v1");
        p.settings_config["api_format"] = json!("openai_responses");
        let body = json!({
            "model": "grok-4.5",
            "tools": [{"type": "namespace", "name": "agents", "tools": [
                {"type": "function", "name": "wait"}
            ]}],
            "input": [{"type": "additional_tools", "tools": [
                {"type": "function", "name": "agents__wait"}
            ]}]
        });
        assert!(matches!(
            prepare_request(body.clone(), &p, Some("grok-4.5")),
            Err(ProxyError::TransformError(message)) if message.contains("collides with a top-level tool")
        ));
        let prepared = prepare_request(json!({"model": "grok-4.5"}), &p, Some("grok-4.5")).unwrap();
        assert!(matches!(
            finalize_request(prepared.context, body),
            Err(ProxyError::TransformError(message)) if message.contains("collides with a top-level tool")
        ));
    }

    #[test]
    fn review_tool_search_type_is_restored_before_id_normalization() {
        let p = provider("third", "https://third.example/v1");
        let context = prepare_request(
            json!({"model":"qwen","input":"hi","tools":[{"type":"tool_search"}]}),
            &p,
            Some("qwen"),
        )
        .unwrap()
        .context;
        let mut body = json!({"output":[{"id":"raw","type":"function_call","name":"tool_search","call_id":"s","arguments":"{\"query\":\"test\"}"}]});
        transform_response(&mut body, &context);
        assert_eq!(body["output"][0]["type"], "tool_search_call");
        assert!(body["output"][0]["id"]
            .as_str()
            .unwrap()
            .starts_with("tsc_"));
    }

    #[test]
    fn review_nested_automation_schema_turns_off_incompatible_strict_mode() {
        let mut body = json!({"tools":[{"type":"namespace","name":"codex_app","tools":[{"type":"function","name":"automation_update","strict":true,"parameters":{"oneOf":[]}}]}]});
        assert_eq!(adapt_automation_update_function_schema(&mut body), 1);
        let tool = &body["tools"][0]["tools"][0];
        assert_eq!(tool["strict"], false);
        assert_eq!(tool["parameters"]["type"], "object");
        assert!(tool["parameters"]["properties"].get("mode").is_some());
        assert_eq!(adapt_automation_update_function_schema(&mut body), 0);
    }

    #[tokio::test]
    async fn review_private_contract_inline_think_stream_is_untouched() {
        use futures::TryStreamExt;
        let p = provider("relay", "https://relay.example/v1");
        let context = prepare_request(json!({"model":"gpt-5.4","input":"hi"}), &p, Some("gpt-5.4"))
            .unwrap()
            .context;
        let raw=b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"<think>native</think>answer\"}\n\n";
        let chunks = transform_response_stream(
            Box::pin(futures::stream::iter(vec![Ok(Bytes::from_static(raw))])),
            context,
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
        assert_eq!(chunks.concat(), raw);
    }
}
