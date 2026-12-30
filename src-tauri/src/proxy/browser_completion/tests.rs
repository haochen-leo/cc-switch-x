//! 使用真实 TCP/HTTP 回环上游覆盖协议转换与公共出口，不替换转发器或数据库实现。
use super::*;
use crate::{
    database::Database,
    provider::Provider,
    proxy::{
        failover_switch::FailoverSwitchManager,
        provider_router::ProviderRouter,
        providers::{codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore},
        server::ProxyState,
        types::{ProxyConfig, ProxyStatus},
    },
    services::usage_stats::LogFilters,
};
use axum::{extract::State, routing::post, Json, Router};
use std::sync::{Arc, Mutex};
use tokio::{
    sync::{Notify, RwLock},
    task::JoinHandle,
};

const COMPLETE: &str = "::browser-complete{title=\"Checked 页面\"}";
const ANSWER: &str = "页面价格是 42 元。";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Wire {
    Chat,
    Anthropic,
    Native,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Only,
    Inline,
    Normal,
    Tool,
    Truncated,
    Repeated,
    Empty,
    HttpError,
    Filtered,
    SecondInline,
    SecondTool,
    Transport,
    Snapshot,
    Sparse,
    SnapshotTool,
    SecondSnapshotTool,
    DoneMissing,
    DoneChanged,
    DoneNull,
    TerminalMissing,
    TerminalChanged,
    NoContentType,
    NoContentTypeNormal,
    OpenTail,
    OpenTailNormal,
    ContextError,
    QuotaError,
    SlowContinuation,
    FailedSnapshotTool,
    IncompleteSnapshotTool,
    SecondFailedSnapshotTool,
    SecondIncompleteSnapshotTool,
    SecondFailedJsonTool,
    SecondIncompleteJsonTool,
}

#[derive(Clone)]
struct Upstream {
    wire: Wire,
    case: Case,
    requests: Arc<Mutex<Vec<Value>>>,
    gate: Option<Arc<Notify>>,
    snapshot_tool_status: Option<Value>,
}

fn request(stream: bool) -> Value {
    json!({
        "model":"fixture-model", "stream":stream, "store":false,
        "instructions":"Keep this stable system prefix.", "prompt_cache_key":"browser-fixture-cache",
        "input":[
            {"role":"user","content":"读取页面价格并回答"},
            {"type":"function_call","namespace":"mcp__cua_repl","name":"js","call_id":"browser-call","arguments":"{}"},
            {"type":"function_call_output","call_id":"browser-call","output":"页面价格：42 元"}
        ],
        "tools":[{"type":"function","name":"mcp__cua_repl__js","description":"Browser fixture","parameters":{"type":"object","properties":{}}}]
    })
}

fn raw_response(wire: Wire, case: Case, leg: usize) -> Value {
    let text = if leg > 1 {
        match case {
            Case::Repeated | Case::SecondTool => COMPLETE.to_string(),
            Case::SecondInline => format!("{COMPLETE}\n\n{ANSWER}"),
            Case::Empty => String::new(),
            _ => ANSWER.to_string(),
        }
    } else {
        match case {
            Case::Inline
            | Case::DoneMissing
            | Case::DoneChanged
            | Case::DoneNull
            | Case::TerminalMissing
            | Case::TerminalChanged => format!("{COMPLETE}\n\n{ANSWER}"),
            Case::Normal | Case::NoContentTypeNormal | Case::OpenTailNormal => ANSWER.to_string(),
            _ => COMPLETE.to_string(),
        }
    };
    let (input, output) = if leg == 1 { (10, 3) } else { (20, 5) };
    let call = (matches!(
        case,
        Case::Tool | Case::SnapshotTool | Case::FailedSnapshotTool | Case::IncompleteSnapshotTool
    ) && leg == 1)
        || (matches!(
            case,
            Case::SecondTool
                | Case::SecondSnapshotTool
                | Case::SecondFailedSnapshotTool
                | Case::SecondIncompleteSnapshotTool
                | Case::SecondFailedJsonTool
                | Case::SecondIncompleteJsonTool
        ) && leg > 1);
    match wire {
        Wire::Chat => {
            let mut message = json!({"role":"assistant","content":text});
            if call {
                message["tool_calls"] = json!([{"id":"followup","type":"function","function":{"name":"mcp__cua_repl__js","arguments":"{}"}}]);
                message["reasoning_content"] = "fixture tool reasoning".into();
            }
            let finish = match case {
                Case::Truncated => "length",
                Case::Filtered => "content_filter",
                _ if call => "tool_calls",
                _ => "stop",
            };
            json!({"id":format!("chatcmpl_{leg}"),"model":"fixture-model","choices":[{"index":0,"message":message,"finish_reason":finish}],"usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input+output,"prompt_tokens_details":{"cached_tokens":2}}})
        }
        Wire::Anthropic => {
            let mut content = vec![json!({"type":"text","text":text})];
            if call {
                content.push(json!({"type":"tool_use","id":"followup","name":"mcp__cua_repl__js","input":{}}));
            }
            let stop = match case {
                Case::Truncated => "max_tokens",
                Case::Filtered => "refusal",
                _ if call => "tool_use",
                _ => "end_turn",
            };
            json!({"id":format!("msg_{leg}"),"type":"message","role":"assistant","model":"fixture-model","content":content,"stop_reason":stop,"usage":{"input_tokens":input,"output_tokens":output,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}})
        }
        Wire::Native => {
            let mut items = vec![
                json!({"id":format!("msg_{leg}"),"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}),
            ];
            if call {
                items.push(json!({"id":"fc_followup","type":"function_call","call_id":"followup","name":"mcp__cua_repl__js","arguments":"{}","status":"completed"}));
            }
            let status = if (case == Case::FailedSnapshotTool && leg == 1)
                || (matches!(
                    case,
                    Case::SecondFailedSnapshotTool | Case::SecondFailedJsonTool
                ) && leg > 1)
            {
                "failed"
            } else if matches!(case, Case::Truncated | Case::Filtered)
                || (case == Case::IncompleteSnapshotTool && leg == 1)
                || (matches!(
                    case,
                    Case::SecondIncompleteSnapshotTool | Case::SecondIncompleteJsonTool
                ) && leg > 1)
            {
                "incomplete"
            } else {
                "completed"
            };
            json!({"id":format!("resp_{leg}"),"object":"response","status":status,"incomplete_details":if case==Case::Truncated {json!({"reason":"max_output_tokens"})}else if case==Case::Filtered {json!({"reason":"content_filter"})}else{Value::Null},"model":"fixture-model","output":items,"usage":{"input_tokens":input,"output_tokens":output,"total_tokens":input+output,"input_tokens_details":{"cached_tokens":2}}})
        }
    }
}

// 上游协议夹具独立构造各自的 SSE；输出文本逐字符分片，覆盖跨 delta 的控制前缀。
fn frames(wire: Wire, response: &Value) -> Vec<Value> {
    let mut events = Vec::new();
    match wire {
        Wire::Chat => {
            let message = &response["choices"][0]["message"];
            if let Some(reasoning) = message.get("reasoning_content") {
                events.push(json!({"id":response["id"],"model":response["model"],"choices":[{"index":0,"delta":{"reasoning_content":reasoning},"finish_reason":null}]}));
            }
            for ch in message["content"].as_str().unwrap_or("").chars() {
                events.push(json!({"id":response["id"],"model":response["model"],"choices":[{"index":0,"delta":{"content":ch.to_string()},"finish_reason":null}]}));
            }
            if let Some(calls) = message.get("tool_calls") {
                let mut call = calls[0].clone();
                call["index"] = 0.into();
                events.push(json!({"id":response["id"],"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":null}]}));
            }
            events.push(json!({"id":response["id"],"model":response["model"],"choices":[{"index":0,"delta":{},"finish_reason":response["choices"][0]["finish_reason"]}],"usage":response["usage"]}));
        }
        Wire::Anthropic => {
            events.push(json!({"type":"message_start","message":{"id":response["id"],"type":"message","role":"assistant","model":response["model"],"content":[],"usage":response["usage"]}}));
            for (index, block) in response["content"].as_array().unwrap().iter().enumerate() {
                let mut start = block.clone();
                if block["type"] == "text" {
                    start["text"] = "".into();
                }
                events.push(
                    json!({"type":"content_block_start","index":index,"content_block":start}),
                );
                if let Some(text) = block["text"].as_str() {
                    for ch in text.chars() {
                        events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":ch.to_string()}}));
                    }
                }
                events.push(json!({"type":"content_block_stop","index":index}));
            }
            events.push(json!({"type":"message_delta","delta":{"stop_reason":response["stop_reason"]},"usage":{"output_tokens":response["usage"]["output_tokens"]}}));
            events.push(json!({"type":"message_stop"}));
        }
        Wire::Native => {
            events.push(json!({"type":"response.created","response":{"id":response["id"],"status":"in_progress","output":[]}}));
            for (index, item) in response["output"].as_array().unwrap().iter().enumerate() {
                let mut added = item.clone();
                added["status"] = "in_progress".into();
                if item["type"] == "message" {
                    added["content"] = json!([]);
                }
                events.push(
                    json!({"type":"response.output_item.added","output_index":index,"item":added}),
                );
                if item["type"] == "message" {
                    events.push(json!({"type":"response.content_part.added","output_index":index,"item_id":item["id"],"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
                    for ch in item["content"][0]["text"].as_str().unwrap().chars() {
                        events.push(json!({"type":"response.output_text.delta","output_index":index,"item_id":item["id"],"content_index":0,"delta":ch.to_string()}));
                    }
                    events.push(json!({"type":"response.output_text.done","output_index":index,"item_id":item["id"],"content_index":0,"text":item["content"][0]["text"]}));
                    events.push(json!({"type":"response.content_part.done","output_index":index,"item_id":item["id"],"content_index":0,"part":item["content"][0]}));
                }
                events.push(
                    json!({"type":"response.output_item.done","output_index":index,"item":item}),
                );
            }
            events.push(json!({"type":match response["status"].as_str(){Some("failed")=>"response.failed",Some("incomplete")=>"response.incomplete",_=>"response.completed"},"response":response}));
        }
    }
    events
}

async fn upstream(State(fixture): State<Upstream>, Json(body): Json<Value>) -> Response {
    let leg = {
        let mut requests = fixture.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    if fixture.case == Case::SlowContinuation && leg > 1 {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    if matches!(
        fixture.case,
        Case::HttpError | Case::ContextError | Case::QuotaError
    ) && leg > 1
    {
        let (status, typ, code) = match fixture.case {
            Case::ContextError => (400, "invalid_request_error", "context_length_exceeded"),
            Case::QuotaError => (429, "insufficient_quota", "insufficient_quota"),
            _ => (429, "rate_limit_error", "rate_limit_exceeded"),
        };
        return Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .header("retry-after", "1")
            .body(Body::from(
                json!({"error":{"message":"fixture quota","type":typ,"code":code,"param":"fixture-param"}}).to_string(),
            ))
            .unwrap();
    }
    let mut response = raw_response(fixture.wire, fixture.case, leg);
    if let Some(status) = &fixture.snapshot_tool_status {
        if let Some(items) = response["output"].as_array_mut() {
            for item in items
                .iter_mut()
                .filter(|item| item["type"] == "function_call")
            {
                if status.is_null() {
                    item.as_object_mut().unwrap().remove("status");
                } else {
                    item["status"] = status.clone();
                }
            }
        }
    }
    if (body["stream"] != true && fixture.case != Case::Sparse)
        || (leg > 1
            && matches!(
                fixture.case,
                Case::SecondFailedJsonTool | Case::SecondIncompleteJsonTool
            ))
    {
        return Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(response.to_string()))
            .unwrap();
    }
    let mut frames = frames(fixture.wire, &response);
    if fixture.case == Case::Transport {
        match fixture.wire {
            Wire::Chat => {
                frames.pop();
            }
            Wire::Anthropic => {
                frames.pop();
                frames.pop();
            }
            Wire::Native => {
                frames.pop();
            }
        }
    }
    if fixture.wire == Wire::Native {
        if matches!(
            fixture.case,
            Case::Snapshot
                | Case::SnapshotTool
                | Case::FailedSnapshotTool
                | Case::IncompleteSnapshotTool
        ) || (matches!(
            fixture.case,
            Case::SecondSnapshotTool
                | Case::SecondFailedSnapshotTool
                | Case::SecondIncompleteSnapshotTool
        ) && leg > 1)
        {
            frames = vec![frames.pop().unwrap()];
        }
        if fixture.case == Case::Sparse {
            frames.last_mut().unwrap()["response"]
                .as_object_mut()
                .unwrap()
                .remove("output");
        }
        if matches!(fixture.case, Case::TerminalMissing | Case::TerminalChanged) {
            frames.retain(|event| event["type"] != "response.output_item.done");
            let item = &mut frames.last_mut().unwrap()["response"]["output"][0];
            item["content"] = json!([{"type":"output_text","text":if fixture.case == Case::TerminalChanged {format!("{COMPLETE} 修订后的答案")} else {COMPLETE.to_string()},"annotations":[]}]);
        }
        for event in &mut frames {
            if event["type"] == "response.output_item.done" {
                match fixture.case {
                    Case::DoneMissing => {
                        event["item"].as_object_mut().unwrap().remove("content");
                    }
                    Case::DoneChanged => {
                        event["item"]["content"][0]["text"] =
                            format!("{COMPLETE} 修订后的答案").into();
                    }
                    Case::DoneNull => {
                        event["item"] = Value::Null;
                    }
                    _ => {}
                }
            }
        }
    }
    let no_content_type = matches!(
        fixture.case,
        Case::NoContentType | Case::NoContentTypeNormal
    );
    let stream = async_stream::stream! {
        let mut gated=false;
        for (i,event) in frames.into_iter().enumerate() {
            let mut event=event;
            if fixture.wire==Wire::Native {event["sequence_number"]=(900+i).into();}
            let wire=if fixture.wire==Wire::Chat {format!("data: {event}\n\n")}else{format!("event: {}\ndata: {event}\n\n",event["type"].as_str().unwrap())};
            // 同时切开 UTF-8 字符和 JSON/SSE 边界，确保没有依赖 chunk 完整性的捷径。
            for piece in wire.as_bytes().chunks(7) {yield Ok::<_,std::io::Error>(Bytes::copy_from_slice(piece));}
            let text=event["delta"].is_string() || event.pointer("/delta/text").is_some() || event.pointer("/choices/0/delta/content").is_some();
            if text && !gated {
                gated=true;
                if fixture.case != Case::NoContentType || leg > 1 {
                    if let Some(gate)=&fixture.gate {gate.notified().await;}
                }
            }
        }
        if fixture.wire==Wire::Chat && fixture.case!=Case::Transport {yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));}
        // 有效终态后持续保活且不关闭 TCP，验证业务收尾不能依赖 EOF 或 idle 计时重置。
        if matches!(fixture.case, Case::OpenTail | Case::OpenTailNormal) {
            loop {
                yield Ok(Bytes::from_static(b": fixture keepalive\n\n"));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    let mut response = Response::builder();
    if !no_content_type {
        response = response.header("content-type", "text/event-stream");
    }
    response.body(Body::from_stream(stream)).unwrap()
}

struct Running {
    url: String,
    state: ProxyState,
    requests: Arc<Mutex<Vec<Value>>>,
    servers: Vec<JoinHandle<()>>,
}
impl Drop for Running {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

async fn serve(router: Router) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (url, task)
}

async fn setup(wire: Wire, case: Case, gate: Option<Arc<Notify>>) -> Running {
    setup_with_tool_status(wire, case, gate, None).await
}

async fn setup_with_tool_status(
    wire: Wire,
    case: Case,
    gate: Option<Arc<Notify>>,
    snapshot_tool_status: Option<Value>,
) -> Running {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let fixture = Upstream {
        wire,
        case,
        requests: requests.clone(),
        gate,
        snapshot_tool_status,
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(upstream))
        .route("/v1/messages", post(upstream))
        .route("/v1/responses", post(upstream))
        .with_state(fixture);
    let (url, upstream_task) = serve(app).await;
    let db = Arc::new(Database::memory().unwrap());
    let format = match wire {
        Wire::Chat => "openai_chat",
        Wire::Anthropic => "anthropic",
        Wire::Native => "openai_responses",
    };
    let provider = Provider::with_id(
        "browser-fixture".into(),
        "Browser fixture".into(),
        json!({"base_url":format!("{url}/v1"),"api_format":format,"auth":{"OPENAI_API_KEY":"fixture-key"}}),
        None,
    );
    db.save_provider("codex", &provider).unwrap();
    db.set_current_provider("codex", &provider.id).unwrap();
    // 开启超时配置需要启用自动故障转移；真实路由器此时只从队列取供应商。
    db.add_to_failover_queue("codex", &provider.id).unwrap();
    let state = ProxyState {
        db: db.clone(),
        config: Arc::new(RwLock::new(ProxyConfig::default())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        start_time: Arc::new(RwLock::new(None)),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        provider_router: Arc::new(ProviderRouter::new(db.clone())),
        gemini_shadow: Arc::new(GeminiShadowStore::default()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        app_handle: None,
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
    };
    let app = Router::new()
        .route(
            "/v1/responses",
            post(crate::proxy::handlers::handle_responses),
        )
        .with_state(state.clone());
    let (url, proxy_task) = serve(app).await;
    Running {
        url,
        state,
        requests,
        servers: vec![upstream_task, proxy_task],
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}
fn events(text: &str) -> Vec<Value> {
    text.replace("\r\n", "\n")
        .split("\n\n")
        .filter_map(parse_event)
        .collect()
}

fn check_stream(events: &[Value], terminal: &Value) {
    let mut added = HashMap::new();
    let mut done = HashMap::new();
    let mut deltas = HashMap::<String, String>::new();
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], i as u64, "{event}");
        match event["type"].as_str().unwrap() {
            "response.output_item.added" => {
                assert!(added
                    .insert(
                        event["item"]["id"].as_str().unwrap().to_string(),
                        event.clone()
                    )
                    .is_none());
            }
            "response.output_item.done" => {
                assert!(done
                    .insert(
                        event["item"]["id"].as_str().unwrap().to_string(),
                        event.clone()
                    )
                    .is_none());
            }
            "response.output_text.delta" => {
                deltas
                    .entry(event["item_id"].as_str().unwrap().to_string())
                    .or_default()
                    .push_str(event["delta"].as_str().unwrap());
            }
            _ => {}
        }
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            ))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "response.created")
            .count(),
        1
    );
    if terminal["status"] == "completed" || terminal["status"] == "incomplete" {
        for (index, item) in terminal["output"].as_array().unwrap().iter().enumerate() {
            let id = item["id"].as_str().unwrap();
            assert_eq!(added[id]["output_index"], index as u64, "added: {events:?}");
            assert_eq!(done[id]["output_index"], index as u64);
            assert_eq!(added[id]["item"]["phase"], item["phase"]);
            assert_eq!(done[id]["item"], *item);
            if item["type"] == "message" {
                assert_eq!(deltas[id], message_text(item));
            }
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_three_protocols_stream_and_json_matrix() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        for stream in [false, true] {
            for case in [
                Case::Only,
                Case::Inline,
                Case::Normal,
                Case::Tool,
                Case::Truncated,
                Case::Repeated,
                Case::Empty,
                Case::HttpError,
                Case::Filtered,
                Case::SecondInline,
                Case::SecondTool,
            ] {
                let running = setup(wire, case, None).await;
                let response = client()
                    .post(format!("{}/v1/responses", running.url))
                    .json(&request(stream))
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let text = response.text().await.unwrap();
                let values = if stream { events(&text) } else { vec![] };
                let terminal = if stream {
                    values.last().unwrap()["response"].clone()
                } else {
                    serde_json::from_str::<Value>(&text).unwrap()
                };
                let sends = if matches!(
                    case,
                    Case::Only
                        | Case::Repeated
                        | Case::Empty
                        | Case::HttpError
                        | Case::SecondInline
                        | Case::SecondTool
                ) {
                    2
                } else {
                    1
                };
                assert_eq!(
                    running.requests.lock().unwrap().len(),
                    sends,
                    "{wire:?} stream={stream} {case:?}: {text}"
                );
                if matches!(case, Case::Repeated | Case::Empty | Case::HttpError) {
                    if stream {
                        assert_eq!(
                            values.last().unwrap()["type"],
                            "response.failed",
                            "{wire:?}: {text}"
                        );
                    } else {
                        assert_eq!(
                            status.as_u16(),
                            if case == Case::HttpError { 429 } else { 502 }
                        );
                        assert!(terminal["error"].is_object());
                    }
                } else {
                    assert!(status.is_success(), "{wire:?}: {text}");
                    let output = terminal["output"].as_array().unwrap();
                    if matches!(case, Case::Only | Case::Inline | Case::SecondInline) {
                        assert_eq!(output.len(), 2, "{wire:?}: {text}");
                        assert_eq!(output[0]["phase"], "commentary");
                        assert_eq!(message_text(&output[0]), COMPLETE);
                        assert_eq!(output[1]["phase"], "final_answer");
                        assert_eq!(message_text(&output[1]), ANSWER);
                        assert_eq!(
                            terminal["usage"]["output_tokens"],
                            if case == Case::Inline { 3 } else { 5 }
                        );
                    }
                }
                if stream {
                    check_stream(&values, &terminal);
                }
                let failed = matches!(
                    case,
                    Case::Repeated
                        | Case::Empty
                        | Case::HttpError
                        | Case::Truncated
                        | Case::Filtered
                );
                let stats = running.state.status.read().await;
                assert_eq!(stats.total_requests, 1, "{wire:?} {case:?} stream={stream}");
                assert_eq!(
                    stats.failed_requests,
                    u64::from(failed),
                    "{wire:?} {case:?} stream={stream}"
                );
                assert_eq!(stats.success_requests, u64::from(!failed));
                assert_eq!(stats.success_rate, if failed { 0.0 } else { 100.0 });
                assert_eq!(stats.last_error.is_some(), failed);
                drop(stats);
                if sends == 2 {
                    let requests = running.requests.lock().unwrap();
                    assert_eq!(requests[0]["model"], requests[1]["model"]);
                    match wire {
                        Wire::Native => {
                            assert_eq!(
                                requests[1]["input"].as_array().unwrap().last().unwrap()["role"],
                                "user"
                            );
                            assert_eq!(
                                requests[0]["prompt_cache_key"],
                                requests[1]["prompt_cache_key"]
                            );
                            assert_eq!(requests[0]["instructions"], requests[1]["instructions"]);
                        }
                        _ => {
                            assert_eq!(
                                requests[1]["messages"].as_array().unwrap().last().unwrap()["role"],
                                "user"
                            );
                            if wire == Wire::Anthropic {
                                assert_eq!(requests[0]["system"], requests[1]["system"]);
                            }
                        }
                    }
                }
                if matches!(case, Case::Only | Case::Repeated | Case::Empty) {
                    let logs = tokio::time::timeout(Duration::from_secs(2), async {
                        loop {
                            let logs = running
                                .state
                                .db
                                .get_request_logs(&LogFilters::default(), 0, 10)
                                .unwrap();
                            if logs.total == 2 {
                                break logs;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("both physical legs must be metered");
                    assert_eq!(logs.data.iter().map(|l| l.output_tokens).sum::<u32>(), 8);
                    assert_eq!(
                        logs.data.iter().map(|l| l.cache_read_tokens).sum::<u32>(),
                        4
                    );
                    assert_ne!(logs.data[0].request_id, logs.data[1].request_id);
                    assert_eq!(running.state.status.read().await.total_requests, 1);
                }
            }
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_normal_text_does_not_wait_for_tail() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        let gate = Arc::new(Notify::new());
        let running = setup(wire, Case::Normal, Some(gate.clone())).await;
        let response = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(true))
            .send()
            .await
            .unwrap();
        let mut bytes = response.bytes_stream();
        let mut text = String::new();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let chunk = bytes.next().await.unwrap().unwrap();
                text.push_str(&String::from_utf8_lossy(&chunk));
                if events(&text)
                    .iter()
                    .any(|e| e["type"] == "response.output_text.delta")
                {
                    break;
                }
            }
        })
        .await
        .expect("ordinary text must arrive while the upstream tail is blocked");
        gate.notify_one();
        while let Some(chunk) = bytes.next().await {
            text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
        assert_eq!(running.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_native_openai_contract_is_exempt() {
    for stream in [false, true] {
        let running = setup(Wire::Native, Case::Only, None).await;
        let mut body = request(stream);
        body["model"] = "gpt-6".into();
        let response = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&body)
            .send()
            .await
            .unwrap();
        let text = response.text().await.unwrap();
        let terminal = if stream {
            events(&text).last().unwrap()["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(running.requests.lock().unwrap().len(), 1);
        assert_eq!(terminal["output"][0]["phase"], Value::Null);
        assert_eq!(message_text(&terminal["output"][0]), COMPLETE);
    }
}

#[test]
fn browser_completion_requires_current_browser_result() {
    let mut body = request(false);
    assert!(request_is_eligible(&body));
    body["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":"explain the browser-complete syntax"}));
    assert!(!request_is_eligible(&body));
    let mut body = request(false);
    body["input"][1]["namespace"] = "another_tool".into();
    assert!(!request_is_eligible(&body));
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_tools_declaration_without_browser_result_passes() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        for stream in [false, true] {
            let running = setup(wire, Case::Only, None).await;
            let mut body = request(stream);
            body["input"] = json!([{"role":"user","content":"Explain the completion syntax"}]);
            let text = client()
                .post(format!("{}/v1/responses", running.url))
                .json(&body)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let terminal = if stream {
                events(&text).last().unwrap()["response"].clone()
            } else {
                serde_json::from_str::<Value>(&text).unwrap()
            };
            assert_eq!(running.requests.lock().unwrap().len(), 1);
            assert_eq!(terminal["output"][0]["phase"], Value::Null);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn browser_completion_json_keeps_original_deadline() {
    let status = Arc::new(RwLock::new(ProxyStatus {
        total_requests: 1,
        success_requests: 1,
        success_rate: 100.0,
        ..Default::default()
    }));
    let response = Response::builder()
        .header("content-type", "application/json")
        .body(Body::from(
            raw_response(Wire::Native, Case::Only, 1).to_string(),
        ))
        .unwrap();
    let result = guard_response(
        response,
        false,
        None,
        Some(tokio::time::Instant::now() + Duration::from_secs(1)),
        0,
        CompletionObserver::new(status.clone(), None),
        |_| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(Response::new(Body::empty()))
        },
    )
    .await;
    assert!(matches!(result, Err(ProxyError::Timeout(_))));
    let stats = status.read().await;
    assert_eq!(stats.total_requests, 1);
    assert_eq!(stats.success_requests, 0);
    assert_eq!(stats.failed_requests, 1);
    assert_eq!(stats.success_rate, 0.0);
    assert!(stats.last_error.as_ref().unwrap().contains("超时"));
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_transport_end_never_continues() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        let running = setup(wire, Case::Transport, None).await;
        let text = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(true))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let values = events(&text);
        assert!(
            matches!(
                values.last().unwrap()["type"].as_str(),
                Some("response.failed" | "response.incomplete")
            ),
            "{wire:?}: {text}"
        );
        assert_eq!(running.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_native_terminal_snapshot_has_complete_lifecycles() {
    let running = setup(Wire::Native, Case::Snapshot, None).await;
    let text = client()
        .post(format!("{}/v1/responses", running.url))
        .json(&request(true))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let values = events(&text);
    let terminal = &values.last().unwrap()["response"];
    assert_eq!(running.requests.lock().unwrap().len(), 2);
    assert_eq!(terminal["output"][0]["phase"], "commentary");
    assert_eq!(message_text(&terminal["output"][1]), ANSWER);
    check_stream(&values, terminal);
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_preserves_physical_and_final_payload_logs() {
    let home = crate::test_support::TempUserHome::new();
    // payload 日志通过 dirs::home_dir() 定位，仅改 CC_SWITCH_TEST_HOME 不足以隔离。
    // 必须在开启正文采集前验证真实日志落点，禁止触及日常日志及其轮转归档。
    assert!(crate::panic_hook::get_log_dir().starts_with(home.path()));
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        for stream in [false, true] {
            for case in [Case::Only, Case::OpenTail] {
                if !stream && case == Case::OpenTail {
                    continue;
                }
                let running = setup(wire, case, None).await;
                running
                    .state
                    .db
                    .set_log_config(&crate::proxy::types::LogConfig {
                        capture_payloads: true,
                        ..Default::default()
                    })
                    .unwrap();
                let session = uuid::Uuid::new_v4().to_string();
                let text = client()
                    .post(format!("{}/v1/responses", running.url))
                    .header("session_id", &session)
                    .json(&request(stream))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert!(text.contains(ANSWER));
                let log = std::fs::read_to_string(
                    crate::panic_hook::get_log_dir().join("cc-switch-payload.log"),
                )
                .unwrap();
                let records = log
                    .split("[PAYLOAD]")
                    .filter(|record| {
                        record
                            .lines()
                            .next()
                            .is_some_and(|line| line.contains(&session))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    records
                        .iter()
                        .filter(|record| record
                            .lines()
                            .next()
                            .unwrap()
                            .contains("phase=upstream_request "))
                        .count(),
                    2,
                    "{wire:?} stream={stream}: both physical requests must stay captured"
                );
                let clients = records
                    .iter()
                    .filter(|record| {
                        record
                            .lines()
                            .next()
                            .unwrap()
                            .contains("phase=client_response ")
                    })
                    .collect::<Vec<_>>();
                // 两轮物理响应及最终合并响应都必须完整采集；持续保活的上游也不等待 EOF。
                assert_eq!(clients.len(), 3, "{wire:?} {case:?} stream={stream}");
                assert!(clients[0].contains(&serde_json::to_string(COMPLETE).unwrap()));
                assert!(clients[1].contains(ANSWER));
                if stream {
                    assert!(clients[0].contains("event: response.completed"));
                    assert!(clients[1].contains("event: response.completed"));
                }
                assert_eq!(
                    records
                        .iter()
                        .filter(|record| record
                            .lines()
                            .next()
                            .unwrap()
                            .contains("phase=upstream_response "))
                        .count(),
                    2
                );
                let delivered = clients.last().unwrap();
                assert!(delivered.contains("\"phase\":\"commentary\""));
                assert!(delivered.contains("\"phase\":\"final_answer\""));
            }
        }
    }
}

async fn check_failed_status(running: &Running) {
    let stats = running.state.status.read().await;
    assert_eq!(stats.total_requests, 1);
    assert_eq!(stats.success_requests, 0);
    assert_eq!(stats.failed_requests, 1);
    assert_eq!(stats.success_rate, 0.0);
    assert!(stats
        .last_error
        .as_ref()
        .is_some_and(|message| !message.is_empty()));
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_sparse_terminal_replays_original_done_items() {
    for stream in [false, true] {
        let running = setup(Wire::Native, Case::Sparse, None).await;
        let text = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(stream))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let values = events(&text);
        let terminal = if stream {
            values.last().unwrap()["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(terminal["status"], "completed");
        assert_eq!(terminal["id"], "resp_1");
        assert_eq!(terminal["usage"]["output_tokens"], 5);
        assert_eq!(message_text(&terminal["output"][1]), ANSWER);
        if stream {
            check_stream(&values, &terminal);
        }
        let requests = running.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let replay = requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "msg_1")
            .unwrap();
        assert_eq!(message_text(replay), COMPLETE);
        assert_eq!(replay["phase"], Value::Null, "续调必须回放原始输出项");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_snapshot_tools_are_delivered_once() {
    for case in [Case::SnapshotTool, Case::SecondSnapshotTool] {
        let running = setup(Wire::Native, case, None).await;
        let text = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(true))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let values = events(&text);
        let terminal = &values.last().unwrap()["response"];
        assert_eq!(terminal["status"], "completed");
        assert_eq!(
            running.requests.lock().unwrap().len(),
            if case == Case::SnapshotTool { 1 } else { 2 }
        );
        assert_eq!(
            values
                .iter()
                .filter(|event| event["type"] == "response.output_item.done"
                    && event["item"]["type"] == "function_call")
                .count(),
            1
        );
        check_stream(&values, terminal);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_inconsistent_done_or_snapshot_fails_without_panic() {
    for case in [
        Case::DoneMissing,
        Case::DoneChanged,
        Case::DoneNull,
        Case::TerminalMissing,
        Case::TerminalChanged,
    ] {
        let running = setup(Wire::Native, case, None).await;
        let text = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(true))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let values = events(&text);
        let last = values.last().unwrap();
        assert_eq!(last["type"], "response.failed", "{case:?}: {text}");
        assert_eq!(
            last["response"]["error"]["code"],
            "terminal_continuation_failed"
        );
        assert_eq!(running.requests.lock().unwrap().len(), 1);
        check_stream(&values, &last["response"]);
        check_failed_status(&running).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_missing_content_type_keeps_both_legs_realtime() {
    for case in [Case::NoContentTypeNormal, Case::NoContentType] {
        let gate = Arc::new(Notify::new());
        let running = setup(Wire::Native, case, Some(gate.clone())).await;
        let response = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(true))
            .send()
            .await
            .unwrap();
        assert!(response.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("text/event-stream"));
        let mut stream = response.bytes_stream();
        let mut text = String::new();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let bytes = stream.next().await.unwrap().unwrap();
                text.push_str(&String::from_utf8_lossy(&bytes));
                if events(&text).iter().any(|event| {
                    event["type"] == "response.output_text.delta" && event["delta"] == "页"
                }) {
                    break;
                }
            }
        })
        .await
        .expect("缺 Content-Type 的首轮/续调都应在上游尾部阻塞时交付正文");
        gate.notify_one();
        while let Some(bytes) = stream.next().await {
            text.push_str(&String::from_utf8_lossy(&bytes.unwrap()));
        }
        let values = events(&text);
        check_stream(&values, &values.last().unwrap()["response"]);
        assert_eq!(
            running.requests.lock().unwrap().len(),
            if case == Case::NoContentType { 2 } else { 1 }
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_terminal_does_not_wait_for_eof_or_keepalive() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        for idle in [0, 1] {
            for case in [Case::OpenTail, Case::OpenTailNormal] {
                let running = setup(wire, case, None).await;
                let mut config = running
                    .state
                    .db
                    .get_proxy_config_for_app("codex")
                    .await
                    .unwrap();
                config.auto_failover_enabled = idle > 0;
                config.streaming_idle_timeout = idle;
                running
                    .state
                    .db
                    .update_proxy_config_for_app(config)
                    .await
                    .unwrap();
                let text = tokio::time::timeout(Duration::from_secs(2), async {
                    client()
                        .post(format!("{}/v1/responses", running.url))
                        .json(&request(true))
                        .send()
                        .await
                        .unwrap()
                        .text()
                        .await
                        .unwrap()
                })
                .await
                .expect("有效终态后仍持续保活，不能阻塞交付或续调");
                let values = events(&text);
                assert!(!values.is_empty(), "{wire:?} idle={idle} {case:?}: {text}");
                let terminal = &values.last().unwrap()["response"];
                assert_eq!(
                    terminal["status"], "completed",
                    "{wire:?} idle={idle} {case:?}: {text}"
                );
                check_stream(&values, terminal);
                let legs = if case == Case::OpenTail { 2 } else { 1 };
                assert_eq!(running.requests.lock().unwrap().len(), legs);
                let logs = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let logs = running
                            .state
                            .db
                            .get_request_logs(&LogFilters::default(), 0, 10)
                            .unwrap();
                        if logs.total == legs as u32 {
                            break logs;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("丢弃终态后的物理流仍须收尾每轮 usage");
                assert_eq!(
                    logs.data.iter().map(|log| log.output_tokens).sum::<u32>(),
                    if legs == 2 { 8 } else { 3 }
                );
            }
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_stream_preserves_structured_http_errors() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        for case in [Case::HttpError, Case::ContextError, Case::QuotaError] {
            let mut errors = Vec::new();
            for stream in [false, true] {
                let running = setup(wire, case, None).await;
                let response = client()
                    .post(format!("{}/v1/responses", running.url))
                    .json(&request(stream))
                    .send()
                    .await
                    .unwrap();
                if !stream {
                    assert_eq!(response.headers()["retry-after"], "1");
                    assert_eq!(
                        response.status().as_u16(),
                        if case == Case::ContextError { 400 } else { 429 }
                    );
                }
                let text = response.text().await.unwrap();
                let value = if stream {
                    let values = events(&text);
                    assert_eq!(values.last().unwrap()["type"], "response.failed");
                    check_stream(&values, &values.last().unwrap()["response"]);
                    values.last().unwrap()["response"].clone()
                } else {
                    serde_json::from_str(&text).unwrap()
                };
                errors.push(value["error"].clone());
                assert_eq!(running.requests.lock().unwrap().len(), 2);
                check_failed_status(&running).await;
            }
            assert_eq!(
                errors[0], errors[1],
                "{wire:?} {case:?}: 流式错误须与规范 JSON 错误相同"
            );
            assert_eq!(errors[0]["param"], "fixture-param");
            assert_eq!(
                errors[0]["code"],
                match case {
                    Case::ContextError => "context_length_exceeded",
                    Case::QuotaError => "insufficient_quota",
                    _ => "rate_limit_exceeded",
                }
            );
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_stream_timeout_corrects_status_once() {
    for wire in [Wire::Chat, Wire::Anthropic, Wire::Native] {
        let running = setup(wire, Case::SlowContinuation, None).await;
        let mut config = running
            .state
            .db
            .get_proxy_config_for_app("codex")
            .await
            .unwrap();
        config.auto_failover_enabled = true;
        config.streaming_idle_timeout = 1;
        running
            .state
            .db
            .update_proxy_config_for_app(config)
            .await
            .unwrap();
        let text = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(true))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let values = events(&text);
        assert!(!values.is_empty(), "{wire:?}: {text}");
        assert_eq!(values.last().unwrap()["type"], "response.failed");
        assert_eq!(
            values.last().unwrap()["response"]["error"]["code"],
            "terminal_continuation_failed"
        );
        assert_eq!(running.requests.lock().unwrap().len(), 2);
        check_failed_status(&running).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_chat_tool_history_uses_client_response_id() {
    for stream in [false, true] {
        let running = setup(Wire::Chat, Case::SecondTool, None).await;
        // 制造真实缓存歧义，排除唯一 call_id 回查恰好掩盖 R1/R2 别名丢失。
        running.state.codex_chat_history.record_response(&json!({"id":"unrelated","output":[
            {"type":"function_call","call_id":"followup","name":"other_tool","arguments":"{\"old\":true}","reasoning_content":"old reasoning"}
        ]})).await;
        let text = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&request(stream))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let terminal: Value = if stream {
            events(&text).last().unwrap()["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        let mut followup = request(stream);
        followup["input"] =
            json!([{"type":"function_call_output","call_id":"followup","output":"done"}]);
        let mut ambiguous = followup.clone();
        assert_eq!(
            running
                .state
                .codex_chat_history
                .enrich_request(&mut ambiguous)
                .await,
            0
        );
        followup["previous_response_id"] = terminal["id"].clone();
        let response = client()
            .post(format!("{}/v1/responses", running.url))
            .json(&followup)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        response.text().await.unwrap();
        let requests = running.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let restored = requests[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_calls"][0]["id"] == "followup")
            .unwrap();
        assert_eq!(
            restored["tool_calls"][0]["function"]["name"],
            "mcp__cua_repl__js"
        );
        assert_eq!(restored["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(restored["reasoning_content"], "fixture tool reasoning");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_chat_tool_history_keeps_unique_call_fallback() {
    for stream in [false, true] {
        for previous in [None, Some("rewritten-client-id")] {
            let running = setup(Wire::Chat, Case::SecondTool, None).await;
            let response = client()
                .post(format!("{}/v1/responses", running.url))
                .json(&request(stream))
                .send()
                .await
                .unwrap();
            response.text().await.unwrap();
            let mut followup = request(stream);
            followup["input"] =
                json!([{"type":"function_call_output","call_id":"followup","output":"done"}]);
            if let Some(previous) = previous {
                followup["previous_response_id"] = previous.into();
            }
            let response = client()
                .post(format!("{}/v1/responses", running.url))
                .json(&followup)
                .send()
                .await
                .unwrap();
            assert!(response.status().is_success());
            response.text().await.unwrap();
            let requests = running.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            let messages = requests[2]["messages"].as_array().unwrap();
            let calls = messages
                .iter()
                .filter(|message| message["tool_calls"][0]["id"] == "followup")
                .collect::<Vec<_>>();
            assert_eq!(
                calls.len(),
                1,
                "stream={stream} previous={previous:?}: {messages:?}"
            );
            assert_eq!(
                calls[0]["tool_calls"][0]["function"]["name"],
                "mcp__cua_repl__js"
            );
            assert_eq!(calls[0]["reasoning_content"], "fixture tool reasoning");
            assert_eq!(running.state.status.read().await.total_requests, 2);
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_completion_failed_snapshot_never_finishes_unfinished_tools() {
    for case in [
        Case::FailedSnapshotTool,
        Case::IncompleteSnapshotTool,
        Case::SecondFailedSnapshotTool,
        Case::SecondIncompleteSnapshotTool,
        Case::SecondFailedJsonTool,
        Case::SecondIncompleteJsonTool,
    ] {
        for status in [
            Value::Null,
            json!("in_progress"),
            json!("incomplete"),
            json!("failed"),
            json!("completed"),
        ] {
            let running =
                setup_with_tool_status(Wire::Native, case, None, Some(status.clone())).await;
            let text = client()
                .post(format!("{}/v1/responses", running.url))
                .json(&request(true))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let values = events(&text);
            let last = values.last().unwrap();
            let kind = if matches!(
                case,
                Case::FailedSnapshotTool
                    | Case::SecondFailedSnapshotTool
                    | Case::SecondFailedJsonTool
            ) {
                "response.failed"
            } else {
                "response.incomplete"
            };
            assert_eq!(last["type"], kind, "{case:?} {status}: {text}");
            let tools = values
                .iter()
                .filter(|event| {
                    event["type"] == "response.output_item.done"
                        && event["item"]["type"] == "function_call"
                })
                .collect::<Vec<_>>();
            assert_eq!(
                tools.len(),
                usize::from(status == "completed"),
                "{case:?} {status}: {text}"
            );
            assert_eq!(
                values
                    .iter()
                    .filter(|event| matches!(
                        event["type"].as_str(),
                        Some("response.completed" | "response.failed" | "response.incomplete")
                    ))
                    .count(),
                1
            );
            for (i, event) in values.iter().enumerate() {
                assert_eq!(event["sequence_number"], i as u64);
            }
            let legs = if matches!(
                case,
                Case::FailedSnapshotTool | Case::IncompleteSnapshotTool
            ) {
                1
            } else {
                2
            };
            assert_eq!(running.requests.lock().unwrap().len(), legs);
            // 未完成调用仍留在失败快照中供排障，不能把它提升成可执行的 done。
            let output = last["response"]["output"].as_array().unwrap();
            assert!(output.iter().any(|item| item["type"] == "function_call"));
            // 已交付的 done 事件必须与终态 output 位置一一对应，未完成工具不得抢占前序索引。
            for event in values
                .iter()
                .filter(|event| event["type"] == "response.output_item.done")
            {
                let index = event["output_index"].as_u64().unwrap() as usize;
                assert_eq!(
                    output.get(index).and_then(|item| item.get("id")),
                    event["item"].get("id"),
                    "{case:?} {status}: output_index={index} 与终态位置错位: {text}"
                );
            }
            check_failed_status(&running).await;
        }
    }
}

#[test]
fn restore_output_and_normal_status_handle_compact_terminal() {
    // 1. output 为空数组 [] 时，若有已完成输出项，仍应恢复；已有非空输出项则不覆盖。
    let mut completed_items = BTreeMap::new();
    completed_items.insert(
        0,
        json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "正文"}]}),
    );
    let mut empty_array = json!({"id": "resp_1", "output": []});
    restore_output(&mut empty_array, &completed_items);
    assert_eq!(empty_array["output"].as_array().unwrap().len(), 1);
    assert_eq!(empty_array["output"][0]["id"], "msg_1");

    let mut existing = json!({"id": "resp_2", "output": [{"id": "orig_1"}]});
    restore_output(&mut existing, &completed_items);
    assert_eq!(existing["output"][0]["id"], "orig_1");

    // 2. response.completed 省略 status 时视作正常完成，显式非 completed 或携带 error 视为异常。
    assert!(is_normal_completed_status(&json!({"id": "resp_1"})));
    assert!(is_normal_completed_status(
        &json!({"id": "resp_1", "status": "completed"})
    ));
    assert!(!is_normal_completed_status(
        &json!({"id": "resp_1", "status": "incomplete"})
    ));
    assert!(!is_normal_completed_status(
        &json!({"id": "resp_1", "status": "failed"})
    ));
    assert!(!is_normal_completed_status(
        &json!({"id": "resp_1", "error": {"message": "boom"}})
    ));
}
