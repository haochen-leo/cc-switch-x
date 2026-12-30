//! HTTP代理服务器
//!
//! 基于Axum的HTTP服务器，处理代理请求
//!
//! Uses a manual hyper HTTP/1.1 accept loop with `preserve_header_case(true)` so
//! that the original header-name casing from the CLI client is captured in a
//! `HeaderCaseMap` extension.  This map is later forwarded to the upstream via
//! the hyper-based HTTP client, producing wire-level header casing identical to
//! a direct (non-proxied) CLI request.

use super::{
    failover_switch::FailoverSwitchManager,
    handlers,
    log_codes::srv as log_srv,
    provider_router::ProviderRouter,
    providers::{codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore},
    types::*,
    ProxyError,
};
use crate::database::Database;
use axum::{
    extract::DefaultBodyLimit,
    routing::{any, get, post},
    Router,
};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{oneshot, RwLock};
use tokio::task::JoinHandle;

/// 代理服务器状态（共享）
#[derive(Clone)]
pub struct ProxyState {
    pub db: Arc<Database>,
    pub config: Arc<RwLock<ProxyConfig>>,
    pub status: Arc<RwLock<ProxyStatus>>,
    pub start_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// 每个应用类型当前使用的 provider (app_type -> (provider_id, provider_name))
    pub current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
    /// 共享的 ProviderRouter（持有熔断器状态，跨请求保持）
    pub provider_router: Arc<ProviderRouter>,
    /// Gemini Native shadow state，用于 thoughtSignature / tool call 回放
    pub gemini_shadow: Arc<GeminiShadowStore>,
    /// Codex Chat bridge history，用于恢复 previous_response_id 指向的 tool call
    pub codex_chat_history: Arc<CodexChatHistoryStore>,
    /// AppHandle，用于发射事件和更新托盘菜单
    pub app_handle: Option<tauri::AppHandle>,
    /// 故障转移切换管理器
    pub failover_manager: Arc<FailoverSwitchManager>,
}

/// 代理HTTP服务器
pub struct ProxyServer {
    config: ProxyConfig,
    state: ProxyState,
    shutdown_tx: Arc<RwLock<Option<oneshot::Sender<()>>>>,
    /// 服务器任务句柄，用于等待服务器实际关闭
    server_handle: Arc<RwLock<Option<JoinHandle<()>>>>,
}

impl ProxyServer {
    pub fn new(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        // 创建共享的 ProviderRouter（熔断器状态将跨所有请求保持）
        let provider_router = Arc::new(ProviderRouter::new(db.clone()));
        // 创建故障转移切换管理器
        let failover_manager = Arc::new(FailoverSwitchManager::new(db.clone()));

        let state = ProxyState {
            db,
            config: Arc::new(RwLock::new(config.clone())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(std::collections::HashMap::new())),
            provider_router,
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            app_handle,
            failover_manager,
        };

        Self {
            config,
            state,
            shutdown_tx: Arc::new(RwLock::new(None)),
            server_handle: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn start(&self) -> Result<ProxyServerInfo, ProxyError> {
        // 检查是否已在运行
        if self.shutdown_tx.read().await.is_some() {
            return Err(ProxyError::AlreadyRunning);
        }

        let addr: SocketAddr =
            format!("{}:{}", self.config.listen_address, self.config.listen_port)
                .parse()
                .map_err(|e| ProxyError::BindFailed(format!("无效的地址: {e}")))?;

        // 创建关闭通道
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        // 构建路由
        let app = self.build_router();

        // 绑定监听器
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| ProxyError::BindFailed(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ProxyError::BindFailed(e.to_string()))?;
        let actual_port = local_addr.port();

        log::info!("[{}] 代理服务器启动于 {local_addr}", log_srv::STARTED);

        // 更新全局代理端口，用于系统代理检测
        crate::proxy::http_client::set_proxy_port(actual_port);
        // 保存关闭句柄
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        // 更新状态
        let mut status = self.state.status.write().await;
        status.running = true;
        status.address = self.config.listen_address.clone();
        status.port = actual_port;
        drop(status);

        // 记录启动时间
        *self.state.start_time.write().await = Some(std::time::Instant::now());

        // 启动服务器 — 使用手动 hyper HTTP/1.1 accept loop
        // 开启 preserve_header_case 以捕获客户端请求头的原始大小写
        let state = self.state.clone();
        let handle = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (stream, _remote_addr) = match result {
                            Ok(v) => v,
                            Err(e) => {
                                log::error!("[{SRV}] accept 失败: {e}", SRV = log_srv::ACCEPT_ERR);
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                continue;
                            }
                        };

                        let app = app.clone();
                        tokio::spawn(async move {
                            // Peek raw TCP bytes to capture original header casing
                            // before hyper parses (and lowercases) the header names.
                            let original_cases = {
                                let mut peek_buf = vec![0u8; 8192];
                                match stream.peek(&mut peek_buf).await {
                                    Ok(n) => {
                                        let cases = super::hyper_client::OriginalHeaderCases::from_raw_bytes(&peek_buf[..n]);
                                        log::debug!(
                                            "[ProxyServer] Peeked {} bytes, captured {} header casings",
                                            n, cases.cases.len()
                                        );
                                        cases
                                    }
                                    Err(e) => {
                                        log::debug!("[ProxyServer] peek failed (non-fatal): {e}");
                                        super::hyper_client::OriginalHeaderCases::default()
                                    }
                                }
                            };

                            // service_fn 将 axum Router（tower::Service）桥接到 hyper
                            let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut router = app.clone();
                                let cases = original_cases.clone();
                                async move {
                                    // 将 hyper::body::Incoming 转为 axum::body::Body，保留 extensions
                                    let (mut parts, body) = req.into_parts();

                                    // Insert our own header case map alongside hyper's internal one
                                    parts.extensions.insert(cases);

                                    let body = axum::body::Body::new(body);
                                    let axum_req = http::Request::from_parts(parts, body);
                                    <Router as tower::Service<http::Request<axum::body::Body>>>::call(&mut router, axum_req).await
                                }
                            });

                            if let Err(e) = hyper::server::conn::http1::Builder::new()
                                .preserve_header_case(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await
                            {
                                // Connection reset / broken pipe 等在代理场景下很常见，debug 级别
                                log::debug!("[{SRV}] connection error: {e}", SRV = log_srv::CONN_ERR);
                            }
                        });
                    }
                    _ = &mut shutdown_rx => {
                        break;
                    }
                }
            }

            // 服务器停止后更新状态
            state.status.write().await.running = false;
            *state.start_time.write().await = None;
        });

        // 保存服务器任务句柄
        *self.server_handle.write().await = Some(handle);

        Ok(ProxyServerInfo {
            address: self.config.listen_address.clone(),
            port: actual_port,
            started_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    pub async fn stop(&self) -> Result<(), ProxyError> {
        // 1. 发送关闭信号
        if let Some(tx) = self.shutdown_tx.write().await.take() {
            let _ = tx.send(());
        } else {
            return Err(ProxyError::NotRunning);
        }

        // 2. 等待服务器任务结束（带 5 秒超时保护）
        if let Some(handle) = self.server_handle.write().await.take() {
            match tokio::time::timeout(std::time::Duration::from_secs(5), handle).await {
                Ok(Ok(())) => {
                    log::info!("[{}] 代理服务器已完全停止", log_srv::STOPPED);
                    Ok(())
                }
                Ok(Err(e)) => {
                    log::warn!("[{}] 代理服务器任务异常终止: {e}", log_srv::TASK_ERROR);
                    Err(ProxyError::StopFailed(e.to_string()))
                }
                Err(_) => {
                    log::warn!(
                        "[{}] 代理服务器停止超时（5秒），强制继续",
                        log_srv::STOP_TIMEOUT
                    );
                    Err(ProxyError::StopTimeout)
                }
            }
        } else {
            Ok(())
        }
    }

    pub async fn get_status(&self) -> ProxyStatus {
        let mut status = self.state.status.read().await.clone();

        // 计算运行时间
        if let Some(start) = *self.state.start_time.read().await {
            status.uptime_seconds = start.elapsed().as_secs();
        }

        // 从 current_providers HashMap 获取每个应用类型当前正在使用的 provider
        let current_providers = self.state.current_providers.read().await;
        status.active_targets = current_providers
            .iter()
            .map(|(app_type, (provider_id, provider_name))| ActiveTarget {
                app_type: app_type.clone(),
                provider_id: provider_id.clone(),
                provider_name: provider_name.clone(),
            })
            .collect();

        status
    }

    /// 更新某个应用类型当前“目标供应商”（用于 UI 展示 active_targets）
    ///
    /// 注意：这不代表该供应商一定已经处理过请求，而是用于“热切换/启用故障转移立即切 P1”
    /// 等场景下，让 UI 能立刻反映最新目标。
    pub async fn set_active_target(&self, app_type: &str, provider_id: &str, provider_name: &str) {
        let mut current_providers = self.state.current_providers.write().await;
        current_providers.insert(
            app_type.to_string(),
            (provider_id.to_string(), provider_name.to_string()),
        );
    }

    fn build_router(&self) -> Router {
        Router::new()
            // 健康检查
            .route("/health", get(handlers::health_check))
            .route("/status", get(handlers::get_status))
            // Claude API (支持带前缀和不带前缀两种格式)
            .route("/v1/messages", post(handlers::handle_messages))
            .route("/claude/v1/messages", post(handlers::handle_messages))
            // Claude Desktop 3P 本地 gateway（独立 provider namespace）
            .route(
                "/claude-desktop/v1/models",
                get(handlers::handle_claude_desktop_models),
            )
            .route(
                "/claude-desktop/v1/messages",
                post(handlers::handle_claude_desktop_messages),
            )
            // OpenAI Chat Completions API (Codex CLI，支持带前缀和不带前缀)
            .route("/chat/completions", post(handlers::handle_chat_completions))
            .route(
                "/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/v1/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/codex/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            // OpenAI Models API (Codex CLI reachability check)
            .route("/models", get(handlers::handle_models))
            .route("/v1/models", get(handlers::handle_models))
            // Codex official auxiliary endpoints. These are not text-generation
            // routes and must not enter the Responses/Chat provider conversion
            // chain. Images routes are registered below through the selected
            // provider's standalone passthrough so third-party ImageGen works.
            .route(
                "/memories/trace_summarize",
                post(handlers::handle_codex_memories_trace_summarize),
            )
            .route(
                "/v1/memories/trace_summarize",
                post(handlers::handle_codex_memories_trace_summarize),
            )
            .route(
                "/v1/v1/memories/trace_summarize",
                post(handlers::handle_codex_memories_trace_summarize),
            )
            .route(
                "/codex/v1/memories/trace_summarize",
                post(handlers::handle_codex_memories_trace_summarize),
            )
            .route("/files", post(handlers::handle_codex_files))
            .route("/v1/files", post(handlers::handle_codex_files))
            .route("/v1/v1/files", post(handlers::handle_codex_files))
            .route("/codex/v1/files", post(handlers::handle_codex_files))
            .route(
                "/files/:file_id/uploaded",
                post(handlers::handle_codex_files),
            )
            .route(
                "/v1/files/:file_id/uploaded",
                post(handlers::handle_codex_files),
            )
            .route(
                "/v1/v1/files/:file_id/uploaded",
                post(handlers::handle_codex_files),
            )
            .route(
                "/codex/v1/files/:file_id/uploaded",
                post(handlers::handle_codex_files),
            )
            .route(
                "/realtime/calls",
                post(handlers::handle_codex_realtime_calls),
            )
            .route(
                "/v1/realtime/calls",
                post(handlers::handle_codex_realtime_calls),
            )
            .route(
                "/v1/v1/realtime/calls",
                post(handlers::handle_codex_realtime_calls),
            )
            .route(
                "/codex/v1/realtime/calls",
                post(handlers::handle_codex_realtime_calls),
            )
            .route(
                "/realtime",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/v1/realtime",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/v1/v1/realtime",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/codex/v1/realtime",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/live",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/v1/live",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/v1/v1/live",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/codex/v1/live",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/live/*path",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/v1/live/*path",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/v1/v1/live/*path",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            .route(
                "/codex/v1/live/*path",
                any(handlers::handle_codex_realtime_websocket_unsupported),
            )
            // OpenAI Responses API (Codex CLI，支持带前缀和不带前缀)。GET 是 WebSocket
            // 握手：Codex 内置的 openai（代理的官方路由）会先试 WebSocket。
            .route(
                "/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            .route(
                "/v1/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            .route(
                "/v1/v1/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            .route(
                "/codex/v1/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            // Grok Build uses the Responses protocol but has an independent
            // provider namespace and failover queue.
            .route(
                "/grokbuild/v1/responses",
                post(handlers::handle_grokbuild_responses),
            )
            // OpenAI Responses Compact API (Codex CLI 远程压缩，透传)
            .route(
                "/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/codex/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/grokbuild/v1/responses/compact",
                post(handlers::handle_grokbuild_responses_compact),
            )
            // Codex standalone Alpha Search API. All local aliases normalize to
            // the selected provider's canonical sibling `/alpha/search` route.
            .route("/alpha/search", post(handlers::handle_alpha_search))
            .route("/v1/alpha/search", post(handlers::handle_alpha_search))
            .route("/v1/v1/alpha/search", post(handlers::handle_alpha_search))
            .route(
                "/codex/v1/alpha/search",
                post(handlers::handle_alpha_search),
            )
            // Codex built-in ImageGen still calls the legacy OpenAI Images API.
            .route(
                "/images/generations",
                post(handlers::handle_images_generations),
            )
            .route(
                "/v1/images/generations",
                post(handlers::handle_images_generations),
            )
            .route(
                "/v1/v1/images/generations",
                post(handlers::handle_images_generations),
            )
            .route(
                "/codex/v1/images/generations",
                post(handlers::handle_images_generations),
            )
            // Codex ImageGen posts to `/images/edits` when it references existing images.
            .route("/images/edits", post(handlers::handle_images_edits))
            .route("/v1/images/edits", post(handlers::handle_images_edits))
            .route("/v1/v1/images/edits", post(handlers::handle_images_edits))
            .route(
                "/codex/v1/images/edits",
                post(handlers::handle_images_edits),
            )
            // Gemini API (支持带前缀和不带前缀)
            //
            // 用 `any(..)` 覆盖所有 HTTP 方法：除了 POST `:generateContent` /
            // `:streamGenerateContent` / `:countTokens` 之外，Gemini SDK / CLI 还会发
            // GET `/models`、GET `/models/<id>` 等只读端点。如果只挂 POST，这些 GET
            // 请求会在路由层 404，绕过本地代理的统计、整流和故障转移。
            .route("/v1beta/*path", any(handlers::handle_gemini))
            .route("/gemini/v1beta/*path", any(handlers::handle_gemini))
            // Gemini 的 GA 版本也叫 /v1，给原 SDK 留一条出口
            .route("/gemini/v1/*path", any(handlers::handle_gemini))
            // 提高默认请求体大小限制（避免 413 Payload Too Large）
            .layer(DefaultBodyLimit::max(200 * 1024 * 1024))
            .with_state(self.state.clone())
    }

    /// 在不重启服务的情况下更新运行时配置
    pub async fn apply_runtime_config(&self, config: &ProxyConfig) {
        *self.state.config.write().await = config.clone();
    }

    /// 热更新熔断器配置
    ///
    /// 将新配置应用到所有已创建的熔断器实例
    pub async fn update_circuit_breaker_configs(
        &self,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state.provider_router.update_all_configs(config).await;
    }

    pub async fn update_circuit_breaker_config_for_app(
        &self,
        app_type: &str,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state
            .provider_router
            .update_app_configs(app_type, config)
            .await;
    }

    /// 重置指定 Provider 的熔断器
    pub async fn reset_provider_circuit_breaker(&self, provider_id: &str, app_type: &str) {
        self.state
            .provider_router
            .reset_provider_breaker(provider_id, app_type)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Provider, ProviderMeta};
    use crate::AppError;
    use axum::http::{header, HeaderMap, StatusCode};
    use serde_json::{json, Value};
    use tokio::sync::Mutex;

    #[derive(Debug)]
    struct CapturedRequest {
        path_and_query: String,
        authorization: Option<String>,
        body: Value,
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn codex_compaction_respects_disabled_failover() {
        let _home = crate::test_support::TestHome::new();
        let captured = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let failure_status = Arc::new(std::sync::atomic::AtomicU16::new(400));
        let upstream = {
            let captured = captured.clone();
            let failure_status = failure_status.clone();
            move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
                let captured = captured.clone();
                let failure_status = failure_status.clone();
                async move {
                    captured
                        .lock()
                        .await
                        .push((uri.path().to_string(), body.clone()));
                    if body["model"] == "gpt-5.6-luna" {
                        let status = failure_status.load(std::sync::atomic::Ordering::Relaxed);
                        return (
                            StatusCode::from_u16(status).unwrap(),
                            axum::Json(json!({"error": {"message": match status {
                                400 => "maximum context length exceeded",
                                401 => "invalid API key",
                                _ => "rate limit exceeded",
                            }}})),
                        );
                    }
                    (
                        StatusCode::OK,
                        axum::Json(json!({
                            "id": "resp_compact_fallback",
                            "object": "response",
                            "status": "completed",
                            "model": body["model"],
                            "output": [{
                                "type": "message", "role": "assistant", "status": "completed",
                                "content": [{"type": "output_text", "text": "Task checkpoint."}]
                            }],
                            "usage": {"input_tokens": 10, "output_tokens": 3, "total_tokens": 13}
                        })),
                    )
                }
            }
        };
        // 通过本地 HTTP 注入候选故障，验证真实路由、转换及重试链，不依赖云端限流。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fault-injection upstream");
        let upstream_addr = listener.local_addr().unwrap();
        let upstream_app = Router::new()
            .route("/v1/responses", post(upstream.clone()))
            .route("/v1/responses/compact", post(upstream));
        let upstream_handle = tokio::spawn(async move {
            axum::serve(listener, upstream_app).await.unwrap();
        });

        let db = Arc::new(Database::memory().unwrap());
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = false;
        config.retry_429_max_retries = 1;
        config.retry_429_initial_delay_ms = 1;
        db.update_proxy_config_for_app(config).await.unwrap();
        for id in ["luna-provider", "flash-provider"] {
            let provider = Provider::with_id(
                id.to_string(),
                id.to_string(),
                json!({
                    "base_url": format!("http://{upstream_addr}/v1"),
                    "auth": {"OPENAI_API_KEY": "test-key"}
                }),
                None,
            );
            db.save_provider("codex", &provider).unwrap();
        }
        let mut aggregate = Provider::with_id(
            "compact-aggregate".to_string(),
            "Compact aggregate".to_string(),
            json!({
                "modelCatalog": {"models": [
                    {"model": "gpt-5.6-luna"}, {"model": "test-flash"}
                ]},
                "codexAggregateRoutes": {
                    "gpt-5.6-luna": {"providerId": "luna-provider", "model": "gpt-5.6-luna"},
                    "test-flash": {"providerId": "flash-provider", "model": "test-flash"}
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &aggregate).unwrap();
        db.set_current_provider("codex", &aggregate.id).unwrap();

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        // 原路由存在时只用原模型；普通采样也不借压缩降级链绕过严格路由。
        let cases = [
            (
                "/v1/responses",
                true,
                "retired/model",
                400,
                vec!["gpt-5.6-luna"],
                false,
            ),
            (
                "/v1/responses",
                true,
                "retired/model",
                401,
                vec!["gpt-5.6-luna"],
                false,
            ),
            (
                "/v1/responses",
                true,
                "retired/model",
                429,
                vec!["gpt-5.6-luna", "gpt-5.6-luna"],
                false,
            ),
            (
                "/v1/responses/compact",
                true,
                "retired/model",
                400,
                vec!["gpt-5.6-luna"],
                false,
            ),
            (
                "/v1/responses",
                true,
                "gpt-5.6-luna",
                400,
                vec!["gpt-5.6-luna"],
                false,
            ),
            (
                "/v1/responses",
                false,
                "gpt-5.6-luna",
                400,
                vec!["gpt-5.6-luna"],
                false,
            ),
            ("/v1/responses", false, "retired/model", 400, vec![], false),
        ];
        for (path, compact, model, status, expected_models, success) in cases {
            captured.lock().await.clear();
            failure_status.store(status, std::sync::atomic::Ordering::Relaxed);
            let prompt = if compact {
                "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary."
            } else {
                "Continue the task."
            };
            let response = client
                .post(format!("http://127.0.0.1:{}{path}", proxy_info.port))
                .json(&json!({
                    "model": model,
                    "input": [{"type": "message", "role": "user", "content": prompt}]
                }))
                .send()
                .await
                .unwrap();
            let response_status = response.status();
            let response_body = response.text().await.unwrap();
            assert_eq!(
                response_status.is_success(),
                success,
                "{path} {model} {status}: {response_body}"
            );
            if success {
                let body: Value = serde_json::from_str(&response_body).unwrap();
                assert_eq!(body["model"], "test-flash");
            }
            let requests = captured.lock().await;
            let models: Vec<_> = requests
                .iter()
                .map(|(_, body)| body["model"].as_str().unwrap())
                .collect();
            assert_eq!(models, expected_models, "{path} {model} {status}");
            assert!(requests
                .iter()
                .all(|(upstream_path, _)| upstream_path == path));
            assert_eq!(
                db.get_current_provider("codex").unwrap().as_deref(),
                Some(aggregate.id.as_str())
            );
        }
        proxy.stop().await.unwrap();
        upstream_handle.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn codex_compaction_preserves_session_tools_for_prefix_cache_across_third_party_protocols(
    ) {
        let _home = crate::test_support::TestHome::new();
        let captured = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let reject_tool_choice_none = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reject_tool_choice_auto = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let upstream = {
            let captured = captured.clone();
            let reject_tool_choice_none = reject_tool_choice_none.clone();
            let reject_tool_choice_auto = reject_tool_choice_auto.clone();
            move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
                let captured = captured.clone();
                let reject_tool_choice_none = reject_tool_choice_none.clone();
                let reject_tool_choice_auto = reject_tool_choice_auto.clone();
                async move {
                    let path = uri.path().to_string();
                    captured.lock().await.push((path.clone(), body.clone()));
                    if (reject_tool_choice_none.load(std::sync::atomic::Ordering::Relaxed)
                        && (body["tool_choice"] == "none"
                            || body["tool_choice"] == json!({"type": "none"})))
                        || (reject_tool_choice_auto.load(std::sync::atomic::Ordering::Relaxed)
                            && body["tool_choice"] == "auto")
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            axum::Json(json!({
                                "error": {
                                    "message": "Invalid request Error: tool_choice not supported",
                                    "type": "invalid_request_error"
                                }
                            })),
                        );
                    }
                    if path.ends_with("/chat/completions") {
                        return (
                            StatusCode::OK,
                            axum::Json(json!({
                                "id": "chatcmpl_1",
                                "object": "chat.completion",
                                "model": body["model"],
                                "choices": [{
                                    "index": 0,
                                    "message": {"role": "assistant", "content": "checkpoint summary"},
                                    "finish_reason": "stop"
                                }],
                                "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}
                            })),
                        );
                    }
                    if path.ends_with("/v1/messages") {
                        return (
                            StatusCode::OK,
                            axum::Json(json!({
                                "id": "msg_1",
                                "type": "message",
                                "role": "assistant",
                                "model": body["model"],
                                "content": [{"type": "text", "text": "checkpoint summary"}],
                                "stop_reason": "end_turn",
                                "usage": {"input_tokens": 10, "output_tokens": 4}
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        axum::Json(json!({
                            "id": "resp_1",
                            "object": "response",
                            "status": "completed",
                            "model": body["model"],
                            "output": [{
                                "type": "message",
                                "role": "assistant",
                                "status": "completed",
                                "content": [{"type": "output_text", "text": "checkpoint summary"}]
                            }],
                            "usage": {"input_tokens": 10, "output_tokens": 4, "total_tokens": 14}
                        })),
                    )
                }
            }
        };
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback upstream");
        let upstream_addr = listener.local_addr().unwrap();
        let upstream_app = Router::new()
            .route("/v1/chat/completions", post(upstream.clone()))
            .route("/v1/messages", post(upstream.clone()))
            .route("/v1/responses", post(upstream));
        let upstream_handle = tokio::spawn(async move {
            axum::serve(listener, upstream_app).await.unwrap();
        });

        let db = Arc::new(Database::memory().unwrap());
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = false;
        db.update_proxy_config_for_app(config).await.unwrap();

        let save_provider = |id: &str, api_format: Option<&str>| {
            let mut settings = json!({
                "base_url": format!("http://{upstream_addr}/v1"),
                "auth": {"OPENAI_API_KEY": "test-key"}
            });
            if let Some(fmt) = api_format {
                settings["api_format"] = json!(fmt);
            }
            let mut provider = Provider::with_id(id.to_string(), id.to_string(), settings, None);
            provider.meta = api_format.map(|fmt| ProviderMeta {
                api_format: Some(fmt.to_string()),
                ..Default::default()
            });
            db.save_provider("codex", &provider).unwrap();
        };
        save_provider("chat-provider", Some("openai_chat"));
        save_provider("anthropic-provider", Some("anthropic"));
        save_provider("native-provider", Some("responses"));

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();

        let sample_tools = json!([
            {
                "type": "function",
                "name": "exec_command",
                "description": "Execute command",
                "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
            },
            {
                "type": "namespace",
                "name": "docs",
                "description": "Docs tools",
                "tools": [{
                    "type": "function",
                    "name": "search",
                    "description": "Search docs",
                    "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
                }]
            }
        ]);
        let normal_body = |model: &str, session_key: &str| {
            json!({
                "model": model,
                "prompt_cache_key": session_key,
                "tools": sample_tools,
                "tool_choice": "auto",
                "parallel_tool_calls": true,
                "input": [{"type": "message", "id": "msg_history", "role": "user", "content": "Run a check."}]
            })
        };
        let compact_body = |model: &str, session_key: &str| {
            json!({
                "model": model,
                "prompt_cache_key": session_key,
                "tools": [],
                "tool_choice": "auto",
                "parallel_tool_calls": false,
                "input": [
                    {"type": "message", "id": "msg_history", "role": "user", "content": "Run a check."},
                    {"type": "message", "id": "msg_compact", "role": "user", "content": "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary."}
                ]
            })
        };
        let post_codex = |body: Value| {
            let client = client.clone();
            let port = proxy_info.port;
            async move {
                client
                    .post(format!("http://127.0.0.1:{port}/v1/responses"))
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };

        // 1. Chat bridge: normal -> local compaction restores exact tools & parallel_tool_calls
        db.set_current_provider("codex", "chat-provider").unwrap();
        captured.lock().await.clear();
        assert!(post_codex(normal_body("qwen4-max", "sess-chat-1"))
            .await
            .status()
            .is_success());
        assert!(post_codex(compact_body("qwen4-max", "sess-chat-1"))
            .await
            .status()
            .is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].0, "/v1/chat/completions");
            assert_eq!(reqs[1].0, "/v1/chat/completions");
            assert_eq!(reqs[1].1["tools"], reqs[0].1["tools"]);
            assert_eq!(reqs[1].1["parallel_tool_calls"], true);
            assert_eq!(reqs[1].1["tool_choice"], reqs[0].1["tool_choice"]);
            let prefix = reqs[0].1["messages"].as_array().unwrap();
            let compact = reqs[1].1["messages"].as_array().unwrap();
            assert_eq!(&compact[..prefix.len()], prefix);
            assert!(compact.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .ends_with("Do not call tools. Return only the handoff summary."));
        }

        // 2. Chat compaction never injects none, even when the upstream rejects it.
        reject_tool_choice_none.store(true, std::sync::atomic::Ordering::Relaxed);
        captured.lock().await.clear();
        let retry_resp = post_codex(compact_body("qwen4-max", "sess-chat-1")).await;
        assert!(retry_resp.status().is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].1["tool_choice"], "auto");
            assert_eq!(reqs[0].1["parallel_tool_calls"], true);
        }
        reject_tool_choice_none.store(false, std::sync::atomic::Ordering::Relaxed);

        // Preserve the existing compatibility retry for gateways rejecting auto too.
        reject_tool_choice_auto.store(true, std::sync::atomic::Ordering::Relaxed);
        captured.lock().await.clear();
        assert!(post_codex(compact_body("qwen4-max", "sess-chat-1"))
            .await
            .status()
            .is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].1["tool_choice"], "auto");
            assert!(reqs[1].1.get("tool_choice").is_none());
            assert_eq!(reqs[1].1["tools"], reqs[0].1["tools"]);
            assert_eq!(reqs[1].1["messages"], reqs[0].1["messages"]);
        }
        reject_tool_choice_auto.store(false, std::sync::atomic::Ordering::Relaxed);

        // 3. Anthropic bridge: normal -> local compaction restores exact tools & omits disable_parallel_tool_use
        db.set_current_provider("codex", "anthropic-provider")
            .unwrap();
        captured.lock().await.clear();
        assert!(post_codex(normal_body("claude-sonnet-4-5", "sess-anth-1"))
            .await
            .status()
            .is_success());
        assert!(post_codex(compact_body("claude-sonnet-4-5", "sess-anth-1"))
            .await
            .status()
            .is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].0, "/v1/messages");
            assert_eq!(reqs[1].0, "/v1/messages");
            assert_eq!(reqs[1].1["tools"], reqs[0].1["tools"]);
            assert_eq!(reqs[1].1["tool_choice"], json!({"type": "none"}));
            assert!(reqs[1].1["tool_choice"]
                .get("disable_parallel_tool_use")
                .is_none());
        }

        // Anthropic retains its existing one-time compatibility retry.
        reject_tool_choice_none.store(true, std::sync::atomic::Ordering::Relaxed);
        captured.lock().await.clear();
        assert!(post_codex(compact_body("claude-sonnet-4-5", "sess-anth-1"))
            .await
            .status()
            .is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].1["tool_choice"], json!({"type": "none"}));
            assert!(reqs[1].1.get("tool_choice").is_none());
            assert_eq!(reqs[1].1["tools"], reqs[0].1["tools"]);
        }
        reject_tool_choice_none.store(false, std::sync::atomic::Ordering::Relaxed);

        // 4. Third-party native Responses: normal -> local compaction restores exact tools & parallel_tool_calls
        db.set_current_provider("codex", "native-provider").unwrap();
        captured.lock().await.clear();
        assert!(post_codex(normal_body("qwen3.8-max", "sess-native-1"))
            .await
            .status()
            .is_success());
        assert!(post_codex(compact_body("qwen3.8-max", "sess-native-1"))
            .await
            .status()
            .is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].0, "/v1/responses");
            assert_eq!(reqs[1].0, "/v1/responses");
            assert_eq!(reqs[1].1["tools"], reqs[0].1["tools"]);
            assert_eq!(reqs[1].1["parallel_tool_calls"], true);
            assert_eq!(reqs[1].1["tool_choice"], reqs[0].1["tool_choice"]);
            let prefix = reqs[0].1["input"].as_array().unwrap();
            let compact = reqs[1].1["input"].as_array().unwrap();
            assert_eq!(&compact[..prefix.len()], prefix);
            assert!(compact.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .ends_with("Do not call tools. Return only the handoff summary."));
        }

        // 5. OpenAI GPT Responses relay: does NOT restore tools onto local compaction
        captured.lock().await.clear();
        assert!(post_codex(normal_body("gpt-5.6-sol", "sess-gpt-1"))
            .await
            .status()
            .is_success());
        assert!(post_codex(compact_body("gpt-5.6-sol", "sess-gpt-1"))
            .await
            .status()
            .is_success());
        {
            let reqs = captured.lock().await;
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[1].1["tools"], json!([]));
            assert_eq!(
                reqs[1].1["input"],
                compact_body("gpt-5.6-sol", "sess-gpt-1")["input"]
            );
        }

        proxy.stop().await.unwrap();
        upstream_handle.abort();
    }

    /// Opt-in real upstream check. Temporary home + in-memory DB keep the probe
    /// out of the user's provider configuration, request logs and session history.
    #[tokio::test]
    #[serial_test::serial]
    #[ignore = "Requires CC_SWITCH_LIVE_DASHSCOPE_API_KEY; makes three billed upstream requests"]
    async fn codex_local_compaction_live_dashscope_prefix_cache() {
        let api_key = std::env::var("CC_SWITCH_LIVE_DASHSCOPE_API_KEY").expect("DashScope API key");
        let _home = crate::test_support::TestHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let mut provider = Provider::with_id(
            "live-dashscope".into(),
            "live-dashscope".into(),
            json!({
                "base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "auth": {"OPENAI_API_KEY": api_key}
            }),
            None,
        );
        provider.meta = Some(
            serde_json::from_value(json!({
                "apiFormat": "openai_chat",
                "codexChatReasoning": {
                    "supportsThinking": true, "supportsEffort": false,
                    "thinkingParam": "thinking", "outputFormat": "auto"
                }
            }))
            .unwrap(),
        );
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", &provider.id).unwrap();
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..Default::default()
            },
            db,
            None,
        );
        let info = proxy.start().await.unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(90))
            .build()
            .unwrap();
        let records = (0..500)
            .map(|i| {
                format!(
                    "Synthetic record {i}: verified calibration value {i:016x}; no pending work.\n"
                )
            })
            .collect::<String>();
        let mut body = json!({
            "model": "qwen4-max", "stream": false, "store": false,
            "prompt_cache_key": uuid::Uuid::new_v4().to_string(),
            "instructions": "Summarize synthetic data only. Never call tools. Reply in one short sentence.",
            "input": [{"type": "message", "role": "user", "content": records + "Reply OK only."}],
            "tools": [{"type": "function", "name": "lookup_record", "parameters": {"type": "object", "properties": {"id": {"type": "integer"}}}}],
            "tool_choice": "auto", "parallel_tool_calls": true,
            "reasoning": {"effort": "none"}, "max_output_tokens": 128
        });
        for stage in ["cold", "warm", "compact"] {
            if stage == "compact" {
                body["stream"] = json!(true);
                body["tools"] = json!([]);
                body["parallel_tool_calls"] = json!(false);
                body["input"].as_array_mut().unwrap().push(json!({
                    "type": "message", "role": "user",
                    "content": "You are performing a CONTEXT CHECKPOINT COMPACTION. Summarize in one short sentence."
                }));
            }
            let response = client
                .post(format!("http://127.0.0.1:{}/v1/responses", info.port))
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let raw = response.text().await.unwrap();
            let result: Value = if stage == "compact" && status.is_success() {
                raw.lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .find(|event| event["type"] == "response.completed")
                    .expect("completed compaction SSE")["response"]
                    .clone()
            } else {
                serde_json::from_str(&raw).expect("Responses JSON")
            };
            assert!(status.is_success(), "{stage}: {result}");
            println!("{stage}: {}", result["usage"]);
            let output = result["output"].as_array().expect("Responses output");
            assert!(output.iter().all(|item| item["type"] != "function_call"));
            assert!(output.iter().any(|item| item["type"] == "message"
                && item["content"].as_array().is_some_and(|parts| parts
                    .iter()
                    .any(|part| part["text"].as_str().is_some_and(|text| !text.is_empty())))));
            if stage == "compact" {
                assert!(
                    result["usage"]["input_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or(0)
                        > 0,
                    "Implicit cache is probabilistic; inspect reported usage on failure"
                );
            }
        }
        proxy.stop().await.unwrap();
    }

    /// A base URL pasted as a complete endpoint with the full-URL switch left off
    /// must derive the sibling standalone endpoint instead of having the
    /// standalone path appended to it.
    #[tokio::test]
    async fn codex_standalone_endpoints_derive_from_pasted_full_base_url() {
        let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let capture_handler = {
            let captured = captured.clone();
            move |request: axum::extract::Request| {
                let captured = captured.clone();
                async move {
                    let (parts, _body) = request.into_parts();
                    captured.lock().await.push(CapturedRequest {
                        path_and_query: parts
                            .uri
                            .path_and_query()
                            .map(|value| value.as_str().to_string())
                            .unwrap_or_else(|| parts.uri.path().to_string()),
                        authorization: parts
                            .headers
                            .get(header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(ToString::to_string),
                        body: Value::Null,
                    });

                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"created":1,"data":[{"b64_json":"aW1hZ2U="}],"usage":{"input_tokens":7,"output_tokens":11,"total_tokens":18}}"#,
                    )
                }
            }
        };
        let mock_app = Router::new()
            .route("/v1/images/generations", post(capture_handler.clone()))
            .route("/v1/images/edits", post(capture_handler.clone()))
            .route("/Gateway/v1/images/edits", post(capture_handler.clone()))
            .route("/v1/alpha/search", post(capture_handler));
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();

        let cases = [
            (
                "pasted-mixed-case-chat-completions",
                format!("http://{mock_addr}/v1/Chat/Completions?api-version=CaseValue"),
                "/v1/images/edits",
                "/v1/images/edits?api-version=CaseValue&client_version=0.145.0",
            ),
            (
                "pasted-mixed-case-images-generations",
                format!("http://{mock_addr}/Gateway/v1/Images/Generations/?api-version=CaseValue#fragment"),
                "/v1/images/edits",
                "/Gateway/v1/images/edits?api-version=CaseValue&client_version=0.145.0",
            ),
            (
                "pasted-mixed-case-images-edits",
                format!("http://{mock_addr}/v1/Images/Edits/"),
                "/v1/images/generations",
                "/v1/images/generations?client_version=0.145.0",
            ),
            (
                "pasted-mixed-case-responses-compact",
                format!("http://{mock_addr}/v1/Responses/Compact/"),
                "/v1/alpha/search",
                "/v1/alpha/search?client_version=0.145.0",
            ),
            (
                "pasted-chat-completions",
                format!("http://{mock_addr}/v1/chat/completions"),
                "/v1/images/generations",
                "/v1/images/generations?client_version=0.145.0",
            ),
            (
                "pasted-chat-completions",
                format!("http://{mock_addr}/v1/chat/completions"),
                "/v1/images/edits",
                "/v1/images/edits?client_version=0.145.0",
            ),
            (
                "pasted-images-generations",
                format!("http://{mock_addr}/v1/images/generations?api-version=test"),
                "/v1/images/edits",
                "/v1/images/edits?api-version=test&client_version=0.145.0",
            ),
            (
                "pasted-responses",
                format!("http://{mock_addr}/v1/responses"),
                "/v1/alpha/search",
                "/v1/alpha/search?client_version=0.145.0",
            ),
        ];

        for (provider_id, base_url, local_path, expected_upstream) in cases {
            let provider = Provider::with_id(
                provider_id.to_string(),
                provider_id.to_string(),
                json!({
                    "base_url": base_url,
                    "auth": {"OPENAI_API_KEY": "upstream-secret"}
                }),
                None,
            );
            db.save_provider("codex", &provider)
                .expect("save pasted base URL provider");
            db.set_current_provider("codex", &provider.id)
                .expect("select pasted base URL provider");

            let response = client
                .post(format!(
                    "http://127.0.0.1:{}{local_path}?client_version=0.145.0",
                    proxy_info.port
                ))
                .header(header::AUTHORIZATION, "Bearer client-secret")
                .json(&json!({"model": "gpt-image-1", "prompt": "pasted base URL"}))
                .send()
                .await
                .expect("send images request");

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{local_path} via {base_url}"
            );
            let request = captured
                .lock()
                .await
                .pop()
                .expect("upstream request captured");
            assert_eq!(
                request.path_and_query, expected_upstream,
                "{local_path} via {base_url}"
            );
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer upstream-secret")
            );
        }

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();
    }

    /// Codex 内置的 openai 先用 WebSocket 连 Responses：握手回 426 它才立即改走 HTTP。
    #[tokio::test]
    async fn responses_websocket_handshake_is_answered_with_upgrade_required() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                ..ProxyConfig::default()
            },
            db,
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();
        for path in [
            "/responses",
            "/v1/responses",
            "/v1/v1/responses",
            "/codex/v1/responses",
        ] {
            let response = client
                .get(format!("http://127.0.0.1:{}{path}", proxy_info.port))
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .send()
                .await
                .expect("websocket handshake");
            assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED, "{path}");
        }
        proxy.stop().await.expect("stop test proxy");
    }

    #[tokio::test]
    async fn codex_images_generation_aliases_forward_and_record_usage() {
        let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let mock_app = Router::new().route(
            "/v1/images/generations",
            post({
                let captured = captured.clone();
                move |request: axum::extract::Request| {
                    let captured = captured.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = axum::body::to_bytes(body, 1024 * 1024)
                            .await
                            .expect("read mock request body");
                        captured.lock().await.push(CapturedRequest {
                            path_and_query: parts
                                .uri
                                .path_and_query()
                                .map(|value| value.as_str().to_string())
                                .unwrap_or_else(|| parts.uri.path().to_string()),
                            authorization: parts
                                .headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            body: serde_json::from_slice(&body).expect("parse mock request body"),
                        });

                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"created":1,"data":[{"b64_json":"aW1hZ2U="}],"usage":{"input_tokens":7,"output_tokens":11,"total_tokens":18}}"#,
                        )
                    }
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        let provider = Provider::with_id(
            "images-api-upstream".to_string(),
            "Images API Upstream".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1"),
                "auth": {"OPENAI_API_KEY": "upstream-secret"}
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save test provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select test provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: true,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();
        let aliases = [
            "/images/generations",
            "/v1/images/generations",
            "/v1/v1/images/generations",
            "/codex/v1/images/generations",
        ];

        for (index, path) in aliases.iter().enumerate() {
            let response = client
                .post(format!(
                    "http://127.0.0.1:{}{}?client_version=0.145.0",
                    proxy_info.port, path
                ))
                .header(header::AUTHORIZATION, "Bearer client-secret")
                .json(&json!({
                    "model": "gpt-image-1",
                    "prompt": format!("image generation alias {index}")
                }))
                .send()
                .await
                .expect("send images request");

            assert_eq!(response.status(), StatusCode::OK, "alias {path}");
            assert_eq!(
                response.text().await.expect("read proxy response"),
                r#"{"created":1,"data":[{"b64_json":"aW1hZ2U="}],"usage":{"input_tokens":7,"output_tokens":11,"total_tokens":18}}"#,
                "alias {path}"
            );
        }

        let (log_count, input_tokens, output_tokens): (i64, i64, i64) =
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let totals = {
                        let conn = crate::database::lock_conn!(db.conn);
                        match conn.query_row(
                            "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0)
                             FROM proxy_request_logs WHERE provider_id = ?1",
                            ["images-api-upstream"],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        ) {
                            Ok(totals) => totals,
                            Err(error) => panic!("query images usage logs: {error}"),
                        }
                    };

                    if totals.0 == aliases.len() as i64 {
                        break Ok::<_, AppError>(totals);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("images usage logs were not recorded")
            .expect("read images usage logs");
        assert_eq!(log_count, aliases.len() as i64);
        assert_eq!(input_tokens, 7 * aliases.len() as i64);
        assert_eq!(output_tokens, 11 * aliases.len() as i64);

        let mut full_url_provider = Provider::with_id(
            "images-api-full-url".to_string(),
            "Images API Full URL".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1/responses?api-version=test"),
                "auth": {"OPENAI_API_KEY": "full-url-secret"}
            }),
            None,
        );
        full_url_provider.meta = Some(ProviderMeta {
            is_full_url: Some(true),
            ..ProviderMeta::default()
        });
        db.save_provider("codex", &full_url_provider)
            .expect("save full URL images provider");
        db.set_current_provider("codex", &full_url_provider.id)
            .expect("select full URL images provider");

        let response = client
            .post(format!(
                "http://127.0.0.1:{}/v1/images/generations?client_version=0.145.0",
                proxy_info.port
            ))
            .header(header::AUTHORIZATION, "Bearer client-secret")
            .json(&json!({
                "model": "gpt-image-1",
                "prompt": "image generation full URL"
            }))
            .send()
            .await
            .expect("send full URL images request");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.text().await.expect("read full URL image response"),
            r#"{"created":1,"data":[{"b64_json":"aW1hZ2U="}],"usage":{"input_tokens":7,"output_tokens":11,"total_tokens":18}}"#
        );

        let captured = captured.lock().await;
        assert_eq!(captured.len(), aliases.len() + 1);
        for (index, request) in captured.iter().take(aliases.len()).enumerate() {
            assert_eq!(
                request.path_and_query,
                "/v1/images/generations?client_version=0.145.0"
            );
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer upstream-secret")
            );
            assert_eq!(request.body["model"], "gpt-image-1");
            assert_eq!(
                request.body["prompt"],
                format!("image generation alias {index}")
            );
        }

        let full_url_request = captured.last().expect("full URL image request captured");
        assert_eq!(
            full_url_request.path_and_query,
            "/v1/images/generations?api-version=test&client_version=0.145.0"
        );
        assert_eq!(
            full_url_request.authorization.as_deref(),
            Some("Bearer full-url-secret")
        );
        assert_eq!(full_url_request.body["model"], "gpt-image-1");
        assert_eq!(full_url_request.body["prompt"], "image generation full URL");

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();
    }

    #[tokio::test]
    async fn codex_images_edit_aliases_forward_and_record_usage() {
        // Real Images API responses carry `input_tokens_details` with text/image
        // splits; the shared Codex usage parser must tolerate them.
        const UPSTREAM_BODY: &str = r#"{"created":1,"data":[{"b64_json":"ZWRpdA=="}],"usage":{"input_tokens":13,"output_tokens":17,"total_tokens":30,"input_tokens_details":{"text_tokens":5,"image_tokens":8}}}"#;
        const IMAGE_DATA_URL: &str = "data:image/png;base64,Zm9v";

        let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let mock_app = Router::new().route(
            "/v1/images/edits",
            post({
                let captured = captured.clone();
                move |request: axum::extract::Request| {
                    let captured = captured.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = axum::body::to_bytes(body, 1024 * 1024)
                            .await
                            .expect("read mock request body");
                        captured.lock().await.push(CapturedRequest {
                            path_and_query: parts
                                .uri
                                .path_and_query()
                                .map(|value| value.as_str().to_string())
                                .unwrap_or_else(|| parts.uri.path().to_string()),
                            authorization: parts
                                .headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            body: serde_json::from_slice(&body).expect("parse mock request body"),
                        });

                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            UPSTREAM_BODY,
                        )
                    }
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        let provider = Provider::with_id(
            "images-edit-upstream".to_string(),
            "Images Edit Upstream".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1"),
                "auth": {"OPENAI_API_KEY": "upstream-secret"}
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save test provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select test provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: true,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();
        let aliases = [
            "/images/edits",
            "/v1/images/edits",
            "/v1/v1/images/edits",
            "/codex/v1/images/edits",
        ];

        for (index, path) in aliases.iter().enumerate() {
            let response = client
                .post(format!(
                    "http://127.0.0.1:{}{}?client_version=0.145.0",
                    proxy_info.port, path
                ))
                .header(header::AUTHORIZATION, "Bearer client-secret")
                .json(&json!({
                    "model": "gpt-image-2",
                    "prompt": format!("image edit alias {index}"),
                    "images": [{"image_url": IMAGE_DATA_URL}]
                }))
                .send()
                .await
                .expect("send images edit request");

            assert_eq!(response.status(), StatusCode::OK, "alias {path}");
            assert_eq!(
                response.text().await.expect("read proxy response"),
                UPSTREAM_BODY,
                "alias {path}"
            );
        }

        let (log_count, input_tokens, output_tokens): (i64, i64, i64) =
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let totals = {
                        let conn = crate::database::lock_conn!(db.conn);
                        match conn.query_row(
                            "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0)
                             FROM proxy_request_logs WHERE provider_id = ?1",
                            ["images-edit-upstream"],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        ) {
                            Ok(totals) => totals,
                            Err(error) => panic!("query images edit usage logs: {error}"),
                        }
                    };

                    if totals.0 == aliases.len() as i64 {
                        break Ok::<_, AppError>(totals);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("images edit usage logs were not recorded")
            .expect("read images edit usage logs");
        assert_eq!(log_count, aliases.len() as i64);
        assert_eq!(input_tokens, 13 * aliases.len() as i64);
        assert_eq!(output_tokens, 17 * aliases.len() as i64);

        // A full URL pasted for the sibling generations route must derive
        // `/images/edits` instead of posting edit payloads to generations.
        let mut full_url_provider = Provider::with_id(
            "images-edit-full-url".to_string(),
            "Images Edit Full URL".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1/images/generations?api-version=test"),
                "auth": {"OPENAI_API_KEY": "full-url-secret"}
            }),
            None,
        );
        full_url_provider.meta = Some(ProviderMeta {
            is_full_url: Some(true),
            ..ProviderMeta::default()
        });
        db.save_provider("codex", &full_url_provider)
            .expect("save full URL images edit provider");
        db.set_current_provider("codex", &full_url_provider.id)
            .expect("select full URL images edit provider");

        let response = client
            .post(format!(
                "http://127.0.0.1:{}/v1/images/edits?client_version=0.145.0",
                proxy_info.port
            ))
            .header(header::AUTHORIZATION, "Bearer client-secret")
            .json(&json!({
                "model": "gpt-image-2",
                "prompt": "image edit full URL",
                "images": [{"image_url": IMAGE_DATA_URL}]
            }))
            .send()
            .await
            .expect("send full URL images edit request");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .text()
                .await
                .expect("read full URL image edit response"),
            UPSTREAM_BODY
        );

        let captured = captured.lock().await;
        assert_eq!(captured.len(), aliases.len() + 1);
        for (index, request) in captured.iter().take(aliases.len()).enumerate() {
            assert_eq!(
                request.path_and_query,
                "/v1/images/edits?client_version=0.145.0"
            );
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer upstream-secret")
            );
            assert_eq!(request.body["model"], "gpt-image-2");
            assert_eq!(request.body["prompt"], format!("image edit alias {index}"));
            assert_eq!(request.body["images"][0]["image_url"], IMAGE_DATA_URL);
        }

        let full_url_request = captured
            .last()
            .expect("full URL image edit request captured");
        assert_eq!(
            full_url_request.path_and_query,
            "/v1/images/edits?api-version=test&client_version=0.145.0"
        );
        assert_eq!(
            full_url_request.authorization.as_deref(),
            Some("Bearer full-url-secret")
        );
        assert_eq!(full_url_request.body["model"], "gpt-image-2");
        assert_eq!(full_url_request.body["prompt"], "image edit full URL");
        assert_eq!(
            full_url_request.body["images"][0]["image_url"],
            IMAGE_DATA_URL
        );

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();
    }

    #[tokio::test]
    async fn alpha_search_routes_forward_to_canonical_upstream() {
        let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let mock_app = Router::new().route(
            "/v1/alpha/search",
            post({
                let captured = captured.clone();
                move |request: axum::extract::Request| {
                    let captured = captured.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = axum::body::to_bytes(body, 1024 * 1024)
                            .await
                            .expect("read mock request body");
                        captured.lock().await.push(CapturedRequest {
                            path_and_query: parts
                                .uri
                                .path_and_query()
                                .map(|value| value.as_str().to_string())
                                .unwrap_or_else(|| parts.uri.path().to_string()),
                            authorization: parts
                                .headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            body: serde_json::from_slice(&body).expect("parse mock request body"),
                        });

                        let mut headers = HeaderMap::new();
                        headers.insert(
                            header::CONTENT_TYPE,
                            "application/json".parse().expect("content type"),
                        );
                        headers.insert(
                            "x-upstream-request-id",
                            "search-1".parse().expect("request id"),
                        );
                        (
                            StatusCode::ACCEPTED,
                            headers,
                            r#"{"encrypted_output":"ciphertext"}"#,
                        )
                    }
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        let provider = Provider::with_id(
            "alpha-search-upstream".to_string(),
            "Alpha Search Upstream".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1"),
                "auth": {"OPENAI_API_KEY": "upstream-secret"}
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save test provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select test provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();
        let aliases = [
            "/alpha/search",
            "/v1/alpha/search",
            "/v1/v1/alpha/search",
            "/codex/v1/alpha/search",
        ];

        for (index, path) in aliases.iter().enumerate() {
            let response = client
                .post(format!(
                    "http://127.0.0.1:{}{}?client_version=0.144.6",
                    proxy_info.port, path
                ))
                .header(header::AUTHORIZATION, "Bearer client-secret")
                .json(&json!({
                    "id": format!("search-{index}"),
                    "model": "gpt-5.6-sol",
                    "commands": {"search_query": [{"q": "test"}]}
                }))
                .send()
                .await
                .expect("send alpha search request");

            assert_eq!(response.status(), StatusCode::ACCEPTED, "alias {path}");
            assert_eq!(
                response
                    .headers()
                    .get("x-upstream-request-id")
                    .and_then(|value| value.to_str().ok()),
                Some("search-1"),
                "alias {path}"
            );
            assert_eq!(
                response.text().await.expect("read proxy response"),
                r#"{"encrypted_output":"ciphertext"}"#,
                "alias {path}"
            );
        }

        // Full-URL providers were the known flaw in the original PR: without a
        // sibling-endpoint rewrite, this request would be posted back to
        // `/v1/responses` instead of `/v1/alpha/search`.
        let mut full_url_provider = Provider::with_id(
            "alpha-search-full-url".to_string(),
            "Alpha Search Full URL".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1/responses?api-version=test"),
                "auth": {"OPENAI_API_KEY": "full-url-secret"}
            }),
            None,
        );
        full_url_provider.meta = Some(ProviderMeta {
            is_full_url: Some(true),
            ..ProviderMeta::default()
        });
        db.save_provider("codex", &full_url_provider)
            .expect("save full URL provider");
        db.set_current_provider("codex", &full_url_provider.id)
            .expect("select full URL provider");

        let response = client
            .post(format!(
                "http://127.0.0.1:{}/v1/alpha/search?client_version=0.144.6",
                proxy_info.port
            ))
            .header(header::AUTHORIZATION, "Bearer client-secret")
            .json(&json!({
                "id": "search-full-url",
                "model": "gpt-5.6-sol",
                "commands": {"search_query": [{"q": "full URL"}]}
            }))
            .send()
            .await
            .expect("send full URL alpha search request");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            response.text().await.expect("read full URL response"),
            r#"{"encrypted_output":"ciphertext"}"#
        );

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();

        let captured = captured.lock().await;
        assert_eq!(captured.len(), aliases.len() + 1);
        for (index, request) in captured.iter().take(aliases.len()).enumerate() {
            assert_eq!(
                request.path_and_query,
                "/v1/alpha/search?client_version=0.144.6"
            );
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer upstream-secret")
            );
            assert_eq!(request.body["id"], format!("search-{index}"));
            assert_eq!(request.body["model"], "gpt-5.6-sol");
            assert_eq!(request.body["commands"]["search_query"][0]["q"], "test");
        }

        let full_url_request = captured.last().expect("full URL request captured");
        assert_eq!(
            full_url_request.path_and_query,
            "/v1/alpha/search?api-version=test&client_version=0.144.6"
        );
        assert_eq!(
            full_url_request.authorization.as_deref(),
            Some("Bearer full-url-secret")
        );
        assert_eq!(full_url_request.body["id"], "search-full-url");
        assert_eq!(
            full_url_request.body["commands"]["search_query"][0]["q"],
            "full URL"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn local_compaction_citation_guard_covers_real_proxy_protocol_matrix() {
        use axum::response::IntoResponse;
        let _home = crate::test_support::TestHome::new();
        const TEXT: &str =
            "摘要<oai-mem-citation>合法引用</oai-mem-citation>正文<oai-mem-citation>完整尾文";
        let expected = TEXT.replacen("正文<oai-mem-citation>", "正文[oai-mem-citation]", 1);
        for format in ["openai_chat", "anthropic", "openai_responses"] {
            let captured = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
            let capture = captured.clone();
            let upstream = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                let capture = capture.clone();
                async move {
                    capture.lock().await.push(headers);
                    let message = json!({"id":"msg_fixture","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":TEXT}]});
                    let response = json!({"id":"r_fixture","object":"response","status":"completed","model":"m","output":[message],"usage":{"input_tokens":10,"output_tokens":3}});
                    if !body["stream"].as_bool().unwrap_or(false) {
                        return axum::Json(match format {
                            "openai_chat"=>json!({"id":"c_fixture","model":"m","choices":[{"message":{"role":"assistant","content":TEXT},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":3}}),
                            "anthropic"=>json!({"id":"msg_fixture","type":"message","role":"assistant","model":"m","content":[{"type":"text","text":TEXT}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":3}}),
                            _=>response,
                        }).into_response();
                    }
                    let events = match format {
                        "openai_chat" => vec![
                            json!({"id":"c_fixture","model":"m","choices":[{"delta":{"role":"assistant","content":TEXT},"finish_reason":null}]}),
                            json!({"id":"c_fixture","model":"m","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":3}}),
                        ],
                        "anthropic" => vec![
                            json!({"type":"message_start","message":{"id":"msg_fixture","type":"message","role":"assistant","model":"m","usage":{"input_tokens":10,"output_tokens":0}}}),
                            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":TEXT}}),
                            json!({"type":"content_block_stop","index":0}),
                            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
                            json!({"type":"message_stop"}),
                        ],
                        _ => vec![
                            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":TEXT}),
                            json!({"type":"response.output_text.done","output_index":0,"content_index":0,"text":TEXT}),
                            json!({"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"output_text","text":TEXT}}),
                            json!({"type":"response.output_item.done","output_index":0,"item":message}),
                            json!({"type":"response.completed","response":response}),
                        ],
                    };
                    let mut wire = events
                        .iter()
                        .map(|v| format!("data: {v}\n\n"))
                        .collect::<String>();
                    if format == "openai_chat" {
                        wire.push_str("data: [DONE]\n\n");
                    }
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures::stream::iter(
                            wire.as_bytes()
                                .chunks(13)
                                .map(|v| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(v)))
                                .collect::<Vec<_>>(),
                        )),
                    )
                        .into_response()
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let upstream_handle = tokio::spawn(async move {
                axum::serve(listener, Router::new().fallback(upstream))
                    .await
                    .unwrap();
            });
            let db = Arc::new(Database::memory().unwrap());
            let provider = Provider::with_id(
                "p".into(),
                "p".into(),
                json!({"base_url":format!("http://{addr}/v1"),"api_format":format,"auth":{"OPENAI_API_KEY":"local-fixture"}}),
                None,
            );
            db.save_provider("codex", &provider).unwrap();
            db.set_current_provider("codex", "p").unwrap();
            let proxy = ProxyServer::new(
                ProxyConfig {
                    listen_port: 0,
                    enable_logging: false,
                    ..Default::default()
                },
                db,
                None,
            );
            let info = proxy.start().await.unwrap();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            for path in ["/v1/responses", "/v1/responses/compact"] {
                for streaming in [false, true] {
                    for compact in [false, true] {
                        let response = client.post(format!("http://127.0.0.1:{}{path}",info.port))
                        .header("chatgpt-account-id","private-account").header("openai-organization","private-org").header("openai-project","private-project")
                        .json(&json!({"model":"m","stream":streaming,"input":[{"type":"message","role":"user","content":if compact {"You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary."} else {"ordinary conversation"}}]})).send().await.unwrap();
                        let status = response.status();
                        let wire = response.text().await.unwrap();
                        assert!(status.is_success(), "{format} {path} {streaming}: {wire}");
                        let expected = if compact { expected.as_str() } else { TEXT };
                        if streaming {
                            let values = wire
                                .lines()
                                .filter_map(|l| l.strip_prefix("data: "))
                                .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                                .collect::<Vec<_>>();
                            let deltas = values
                                .iter()
                                .filter(|v| v["type"] == "response.output_text.delta")
                                .filter_map(|v| v["delta"].as_str())
                                .collect::<String>();
                            assert_eq!(deltas, expected, "{format} {path} compact={compact}");
                            let terminal = values
                                .iter()
                                .find(|v| v["type"] == "response.completed")
                                .unwrap();
                            assert_eq!(
                                terminal["response"]["output"][0]["content"][0]["text"],
                                expected
                            );
                        } else {
                            assert_eq!(
                                serde_json::from_str::<Value>(&wire).unwrap()["output"][0]
                                    ["content"][0]["text"],
                                expected
                            );
                        }
                    }
                }
            }
            for headers in captured.lock().await.iter() {
                for key in [
                    "chatgpt-account-id",
                    "openai-organization",
                    "openai-project",
                ] {
                    assert!(!headers.contains_key(key), "identity leak: {format} {key}");
                }
            }
            proxy.stop().await.unwrap();
            upstream_handle.abort();
        }
    }

    #[tokio::test]
    async fn third_party_card_explicit_openai_org_and_project_headers_survive_client_strip() {
        use axum::response::IntoResponse;

        let captured = Arc::new(tokio::sync::Mutex::new(Vec::<HeaderMap>::new()));
        let seen = captured.clone();
        let app = Router::new().route(
            "/v1/responses",
            post(move |headers: HeaderMap, _body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    seen.lock().await.push(headers);
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        json!({
                            "id": "resp_hdr",
                            "object": "response",
                            "status": "completed",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}]
                        })
                        .to_string(),
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Arc::new(Database::memory().unwrap());
        let mut provider = Provider::with_id(
            "third-party-org".into(),
            "Third Party Org".into(),
            json!({
                "base_url": format!("http://{addr}/v1"),
                "auth": {"OPENAI_API_KEY": "local-fixture"}
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            local_proxy_request_overrides: Some(crate::provider::LocalProxyRequestOverrides {
                headers: std::collections::HashMap::from([
                    (
                        "OpenAI-Organization".to_string(),
                        "org-card-explicit".to_string(),
                    ),
                    (
                        "OpenAI-Project".to_string(),
                        "proj-card-explicit".to_string(),
                    ),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        });
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", "third-party-org").unwrap();

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..Default::default()
            },
            db,
            None,
        );
        let info = proxy.start().await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("http://127.0.0.1:{}/v1/responses", info.port))
            .header("chatgpt-account-id", "client-private-account")
            .header("openai-organization", "client-private-org")
            .header("openai-project", "client-private-project")
            .json(&json!({"model": "m", "stream": false, "input": "hello"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());

        let headers_list = captured.lock().await;
        assert_eq!(headers_list.len(), 1);
        let upstream_headers = &headers_list[0];
        assert!(
            !upstream_headers.contains_key("chatgpt-account-id"),
            "客户端 chatgpt-account-id 必须被剥离"
        );
        assert_eq!(
            upstream_headers
                .get("openai-organization")
                .and_then(|v| v.to_str().ok()),
            Some("org-card-explicit"),
            "卡片显式配置的 OpenAI-Organization 必须保留且覆盖客户端原值"
        );
        assert_eq!(
            upstream_headers
                .get("openai-project")
                .and_then(|v| v.to_str().ok()),
            Some("proj-card-explicit"),
            "卡片显式配置的 OpenAI-Project 必须保留且覆盖客户端原值"
        );

        proxy.stop().await.unwrap();
        upstream_handle.abort();
    }
}
