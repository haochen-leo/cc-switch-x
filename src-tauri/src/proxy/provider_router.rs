//! 供应商路由器模块
//!
//! 负责选择和管理代理目标供应商，实现智能故障转移

use crate::app_config::AppType;
use crate::database::Database;
use crate::error::AppError;
use crate::provider::Provider;
use crate::proxy::circuit_breaker::{AllowResult, CircuitBreaker, CircuitBreakerConfig};
use crate::proxy::model_mapper::ModelMapping;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Codex Official requests carry the selected account's native Authorization
/// header. Reusing that request against another account card would cross the
/// account boundary, so these cards must never participate in provider retry.
pub(crate) fn provider_supports_failover(app_type: &str, provider: &Provider) -> bool {
    app_type != AppType::Codex.as_str()
        || (!provider.is_codex_aggregate()
            && !crate::proxy::providers::is_codex_official_provider(provider))
}

/// 供应商路由器
pub struct ProviderRouter {
    /// 数据库连接
    db: Arc<Database>,
    /// 熔断器管理器 - key 格式: "app_type:provider_id"
    circuit_breakers: Arc<RwLock<HashMap<String, Arc<CircuitBreaker>>>>,
}

impl ProviderRouter {
    /// 创建新的供应商路由器
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            circuit_breakers: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 选择可用的供应商（支持故障转移）
    ///
    /// 返回按优先级排序的可用供应商列表：
    /// - 故障转移关闭时：仅返回当前供应商
    /// - 故障转移开启时：仅使用故障转移队列，按队列顺序依次尝试（P1 → P2 → ...）
    pub async fn select_providers(&self, app_type: &str) -> Result<Vec<Provider>, AppError> {
        let mut result = Vec::new();
        let mut total_providers = 0usize;
        let mut circuit_open_count = 0usize;
        let current_id = AppType::from_str(app_type)
            .ok()
            .and_then(|app_enum| {
                crate::settings::get_effective_current_provider(&self.db, &app_enum)
                    .ok()
                    .flatten()
            })
            .or_else(|| self.db.get_current_provider(app_type).ok().flatten());
        let current_provider = current_id
            .as_deref()
            .map(|id| self.db.get_provider_by_id(id, app_type))
            .transpose()?
            .flatten();

        // 检查该应用的自动故障转移开关是否开启（从 proxy_config 表读取）
        let auto_failover_enabled = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(config) => config.auto_failover_enabled,
            Err(e) => {
                log::error!("[{app_type}] 读取 proxy_config 失败: {e}，默认禁用故障转移");
                false
            }
        };

        if auto_failover_enabled
            && current_provider
                .as_ref()
                .is_some_and(|provider| !provider_supports_failover(app_type, provider))
        {
            // A selected Codex Official account is an explicit account choice.
            // Keep it as a single route even if an old failover setting remains
            // enabled; retrying would reuse its inbound token for another card.
            total_providers = 1;
            result.push(current_provider.expect("checked above"));
        } else if auto_failover_enabled {
            // 故障转移开启：仅按队列顺序依次尝试（P1 → P2 → ...）
            let all_providers = self.db.get_all_providers(app_type)?;

            // 使用 DAO 返回的排序结果，确保和前端展示一致
            let ordered_ids: Vec<String> = self
                .db
                .get_failover_queue(app_type)?
                .into_iter()
                .map(|item| item.provider_id)
                .collect();

            for provider_id in ordered_ids {
                let Some(provider) = all_providers.get(&provider_id).cloned() else {
                    continue;
                };
                if !provider_supports_failover(app_type, &provider) {
                    continue;
                }
                total_providers += 1;

                let circuit_key = format!("{app_type}:{}", provider.id);
                let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;

                if breaker.is_available().await {
                    result.push(provider);
                } else {
                    circuit_open_count += 1;
                }
            }
        } else {
            // 故障转移关闭：仅使用当前供应商，跳过熔断器检查
            if let Some(current) = current_provider {
                total_providers = 1;
                result.push(current);
            }
        }

        if result.is_empty() {
            if total_providers > 0 && circuit_open_count == total_providers {
                log::warn!("[{app_type}] [FO-004] 所有供应商均已熔断");
                return Err(AppError::AllProvidersCircuitOpen);
            } else {
                log::warn!("[{app_type}] [FO-005] 未配置供应商");
                return Err(AppError::NoProvidersConfigured);
            }
        }

        Ok(result)
    }

    /// 按请求内容选择可用供应商（Claude 与 Codex 聚合入口支持模型级路由）
    ///
    /// 流程：
    /// 1. 从当前供应商的 env 映射模型名（如 claude-sonnet-4-6 → kimi-k2.6）
    /// 2. 从当前供应商的 routing 选择目标供应商
    /// 3. 返回 (供应商列表, 是否路由命中, 已映射的模型名)
    ///
    /// 规则：
    /// - Codex 聚合入口：按统一模型目录中的精确 model 路由到真实 Provider
    /// - 其它非 Claude：等同 `select_providers`，不做模型映射
    /// - Claude 无路由配置：回退默认链路
    ///
    /// 辅助官方协议复用当前官方卡；聚合/第三方投影的原生登录归内置官方卡管理。
    pub(crate) fn codex_auxiliary_official_provider(&self) -> Result<Option<Provider>, AppError> {
        if let Some(id) = self.resolve_current_provider_id("codex") {
            if let Some(provider) = self.db.get_provider_by_id(&id, "codex")? {
                if crate::proxy::providers::is_codex_official_provider(&provider) {
                    return Ok(Some(provider));
                }
            }
        }
        self.db
            .get_provider_by_id(crate::database::CODEX_OFFICIAL_PROVIDER_ID, "codex")
    }

    /// 独立搜索/图像协议没有聚合聊天模型。只允许已启用的官方路由，且不覆写其业务 model。
    pub async fn select_providers_for_standalone_request(
        &self,
        body: &Value,
    ) -> Result<(Vec<Provider>, bool), AppError> {
        let current = self
            .resolve_current_provider_id("codex")
            .map(|id| self.db.get_provider_by_id(&id, "codex"))
            .transpose()?
            .flatten();
        if !current.as_ref().is_some_and(Provider::is_codex_aggregate) {
            return self.select_providers_for_request_inner("codex", body).await;
        }
        let current = current.unwrap();
        let official_enabled =
            crate::codex_config::codex_aggregate_has_official_route(&current.settings_config);
        if official_enabled {
            if let Some(provider) = self.db.get_provider_by_id("codex-official", "codex")? {
                return Ok((vec![provider], true));
            }
        }
        Err(AppError::Message(
            "聚合独立搜索/图像请求需要启用 OpenAI 官方模型路由".into(),
        ))
    }

    pub async fn select_providers_for_request(
        &self,
        app_type: &str,
        request_body: &Value,
    ) -> Result<(Vec<Provider>, bool), AppError> {
        self.select_providers_for_request_inner(app_type, request_body)
            .await
    }

    /// 为 Codex `/responses/compact` 选择供应商。
    ///
    /// 历史会话可能引用已经从聚合来源中移除的模型。仅对 compact 请求允许从当前
    /// 聚合路由中自动选择一个替代模型，普通采样请求仍保持严格路由语义。
    pub async fn select_providers_for_compact_request(
        &self,
        app_type: &str,
        request_body: &Value,
    ) -> Result<(Vec<Provider>, bool), AppError> {
        if app_type != AppType::Codex.as_str() {
            return self
                .select_providers_for_request_inner(app_type, request_body)
                .await;
        }

        let Some(current_provider_id) = self.resolve_current_provider_id(app_type) else {
            return self
                .select_providers_for_request_inner(app_type, request_body)
                .await;
        };
        let Some(current_provider) = self.db.get_provider_by_id(&current_provider_id, app_type)?
        else {
            return self
                .select_providers_for_request_inner(app_type, request_body)
                .await;
        };
        if !current_provider.is_codex_aggregate() {
            return self
                .select_providers_for_request_inner(app_type, request_body)
                .await;
        }

        let request_model = request_body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| {
                AppError::Message("Codex 聚合请求缺少 model，无法选择真实供应商".to_string())
            })?;
        let routes = current_provider
            .settings_config
            .get("codexAggregateRoutes")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AppError::Message(format!("Codex 聚合模型未配置路由: {request_model}"))
            })?;

        if Self::find_codex_aggregate_route(routes, request_model).is_some() {
            return self
                .select_providers_for_request_inner(app_type, request_body)
                .await;
        }

        let fallback_routes =
            Self::codex_aggregate_compact_fallback_routes(&current_provider, routes);
        let mut providers = Vec::with_capacity(fallback_routes.len());
        let mut selected_models = Vec::with_capacity(fallback_routes.len());
        let mut last_error = None;

        for (route_model, _) in fallback_routes {
            let mut candidate_body = request_body.clone();
            candidate_body["model"] = Value::String(route_model.to_string());
            match self.resolve_codex_aggregate_target(app_type, &candidate_body) {
                Ok(Some(provider)) => {
                    let upstream_model = provider
                        .settings_config
                        .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                        .and_then(Value::as_str)
                        .unwrap_or(route_model);
                    selected_models.push(upstream_model.to_string());
                    providers.push(provider);
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!(
                        "[codex] Compact 自动降级候选不可用: route={}, error={}",
                        route_model,
                        error
                    );
                    last_error = Some(error);
                }
            }
        }

        if providers.is_empty() {
            return Err(last_error.unwrap_or_else(|| {
                AppError::Message(format!(
                    "Codex 聚合没有可用于上下文压缩的启用模型: {request_model}"
                ))
            }));
        }

        log::warn!(
            "[codex] Compact 历史模型路由不存在，自动降级链: {} -> [{}]",
            request_model,
            selected_models.join(" -> ")
        );
        Ok((providers, true))
    }

    async fn select_providers_for_request_inner(
        &self,
        app_type: &str,
        request_body: &Value,
    ) -> Result<(Vec<Provider>, bool), AppError> {
        if app_type == AppType::Codex.as_str() {
            if let Some(target_provider) =
                self.resolve_codex_aggregate_target(app_type, request_body)?
            {
                return Ok((vec![target_provider], true));
            }
            let fallback_chain = self.select_providers(app_type).await?;
            return Ok((fallback_chain, false));
        }

        if app_type != AppType::Claude.as_str() {
            let fallback_chain = self.select_providers(app_type).await?;
            return Ok((fallback_chain, false));
        }

        let Some(target_provider_id) = self.resolve_claude_route_target(app_type, request_body)?
        else {
            let fallback_chain = self.select_providers(app_type).await?;
            return Ok((fallback_chain, false));
        };

        let Some(target_provider) = self.db.get_provider_by_id(&target_provider_id, app_type)?
        else {
            log::warn!(
                "[{app_type}] Claude 模型路由命中不存在的 provider_id={target_provider_id}，回退默认链路"
            );
            let fallback_chain = self.select_providers(app_type).await?;
            return Ok((fallback_chain, false));
        };

        let auto_failover_enabled = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(config) => config.auto_failover_enabled,
            Err(e) => {
                log::error!("[{app_type}] 读取 proxy_config 失败: {e}，默认禁用故障转移");
                false
            }
        };

        // 关闭自动故障转移时，保持单链路语义：
        // 命中模型路由后只尝试目标供应商，不参与自动重试/熔断链路切换。
        if !auto_failover_enabled {
            return Ok((vec![target_provider], true));
        }

        // 自动故障转移开启时：
        // 1) 模型路由决定第一跳（target）
        // 2) failover 队列作为后续兜底（去重）
        // 3) 默认链路报错（全熔断/未配置）不应阻断 target 尝试
        let fallback_chain = match self.select_providers(app_type).await {
            Ok(chain) => chain,
            Err(AppError::AllProvidersCircuitOpen) | Err(AppError::NoProvidersConfigured) => {
                log::warn!(
                    "[{app_type}] 默认链路不可用，但模型路由命中 provider_id={target_provider_id}，将仅尝试路由目标"
                );
                Vec::new()
            }
            Err(e) => return Err(e),
        };

        let mut routed = Vec::with_capacity(fallback_chain.len() + 1);
        routed.push(target_provider);
        routed.extend(
            fallback_chain
                .into_iter()
                .filter(|p| p.id != target_provider_id),
        );
        Ok((routed, true))
    }

    /// 请求执行前获取熔断器“放行许可”
    ///
    /// - Closed：直接放行
    /// - Open：超时到达后切到 HalfOpen 并放行一次探测
    /// - HalfOpen：按限流规则放行探测
    ///
    /// 注意：调用方必须在请求结束后通过 `record_result()` 释放 HalfOpen 名额，
    /// 否则会导致该 Provider 长时间无法进入探测状态。
    pub async fn allow_provider_request(&self, provider_id: &str, app_type: &str) -> AllowResult {
        let circuit_key = format!("{app_type}:{provider_id}");
        let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;
        breaker.allow_request().await
    }

    /// 记录供应商请求结果
    pub async fn record_result(
        &self,
        provider_id: &str,
        app_type: &str,
        used_half_open_permit: bool,
        success: bool,
        error_msg: Option<String>,
    ) -> Result<(), AppError> {
        // 1. 按应用独立获取熔断器配置
        let failure_threshold = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(app_config) => app_config.circuit_failure_threshold,
            Err(_) => 5, // 默认值
        };

        // 2. 更新熔断器状态
        let circuit_key = format!("{app_type}:{provider_id}");
        let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;

        if success {
            breaker.record_success(used_half_open_permit).await;
        } else {
            breaker.record_failure(used_half_open_permit).await;
        }

        // 3. 更新数据库健康状态（使用配置的阈值）
        self.db
            .update_provider_health_with_threshold(
                provider_id,
                app_type,
                success,
                error_msg.clone(),
                failure_threshold,
            )
            .await?;

        Ok(())
    }

    /// 重置熔断器（手动恢复）
    pub async fn reset_circuit_breaker(&self, circuit_key: &str) {
        let breakers = self.circuit_breakers.read().await;
        if let Some(breaker) = breakers.get(circuit_key) {
            breaker.reset().await;
        }
    }

    /// 重置指定供应商的熔断器
    pub async fn reset_provider_breaker(&self, provider_id: &str, app_type: &str) {
        let circuit_key = format!("{app_type}:{provider_id}");
        self.reset_circuit_breaker(&circuit_key).await;
    }

    /// 仅释放 HalfOpen permit，不影响健康统计（neutral 接口）
    ///
    /// 用于整流器等场景：请求结果不应计入 Provider 健康度，
    /// 但仍需释放占用的探测名额，避免 HalfOpen 状态卡死
    pub async fn release_permit_neutral(
        &self,
        provider_id: &str,
        app_type: &str,
        used_half_open_permit: bool,
    ) {
        if !used_half_open_permit {
            return;
        }
        let circuit_key = format!("{app_type}:{provider_id}");
        let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;
        breaker.release_half_open_permit();
    }

    /// 更新所有熔断器的配置（热更新）
    pub async fn update_all_configs(&self, config: CircuitBreakerConfig) {
        let breakers = self.circuit_breakers.read().await;
        for breaker in breakers.values() {
            breaker.update_config(config.clone()).await;
        }
    }

    /// 更新指定应用已创建熔断器的配置（热更新）
    pub async fn update_app_configs(&self, app_type: &str, config: CircuitBreakerConfig) {
        let prefix = format!("{app_type}:");
        let breakers = self.circuit_breakers.read().await;
        for (key, breaker) in breakers.iter() {
            if key.starts_with(&prefix) {
                breaker.update_config(config.clone()).await;
            }
        }
    }

    /// 获取熔断器状态
    #[allow(dead_code)]
    pub async fn get_circuit_breaker_stats(
        &self,
        provider_id: &str,
        app_type: &str,
    ) -> Option<crate::proxy::circuit_breaker::CircuitBreakerStats> {
        let circuit_key = format!("{app_type}:{provider_id}");
        let breakers = self.circuit_breakers.read().await;

        if let Some(breaker) = breakers.get(&circuit_key) {
            Some(breaker.get_stats().await)
        } else {
            None
        }
    }

    /// 获取或创建熔断器
    async fn get_or_create_circuit_breaker(&self, key: &str) -> Arc<CircuitBreaker> {
        // 先尝试读锁获取
        {
            let breakers = self.circuit_breakers.read().await;
            if let Some(breaker) = breakers.get(key) {
                return breaker.clone();
            }
        }

        // 如果不存在，获取写锁创建
        let mut breakers = self.circuit_breakers.write().await;

        // 双重检查，防止竞争条件
        if let Some(breaker) = breakers.get(key) {
            return breaker.clone();
        }

        // 从 key 中提取 app_type (格式: "app_type:provider_id")
        let app_type = key.split(':').next().unwrap_or("claude");

        // 按应用独立读取熔断器配置
        let config = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(app_config) => crate::proxy::circuit_breaker::CircuitBreakerConfig {
                failure_threshold: app_config.circuit_failure_threshold,
                success_threshold: app_config.circuit_success_threshold,
                timeout_seconds: app_config.circuit_timeout_seconds as u64,
                error_rate_threshold: app_config.circuit_error_rate_threshold,
                min_requests: app_config.circuit_min_requests,
            },
            Err(_) => crate::proxy::circuit_breaker::CircuitBreakerConfig::default(),
        };

        let breaker = Arc::new(CircuitBreaker::new(config));
        breakers.insert(key.to_string(), breaker.clone());

        breaker
    }

    fn resolve_current_provider_id(&self, app_type: &str) -> Option<String> {
        AppType::from_str(app_type)
            .ok()
            .and_then(|app_enum| {
                crate::settings::get_effective_current_provider(&self.db, &app_enum)
                    .ok()
                    .flatten()
            })
            .or_else(|| self.db.get_current_provider(app_type).ok().flatten())
    }

    fn resolve_codex_aggregate_target(
        &self,
        app_type: &str,
        request_body: &Value,
    ) -> Result<Option<Provider>, AppError> {
        let Some(current_provider_id) = self.resolve_current_provider_id(app_type) else {
            return Ok(None);
        };
        let Some(current_provider) = self.db.get_provider_by_id(&current_provider_id, app_type)?
        else {
            return Ok(None);
        };
        if !current_provider.is_codex_aggregate() {
            return Ok(None);
        }

        let request_model = request_body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| {
                AppError::Message("Codex 聚合请求缺少 model，无法选择真实供应商".to_string())
            })?;
        let (target_provider_id, upstream_model) =
            Self::resolve_codex_aggregate_route(&current_provider, request_model)?;
        let target_provider_id = target_provider_id.as_str();
        let upstream_model = upstream_model.as_str();
        if target_provider_id.is_empty() {
            return Err(AppError::Message(format!(
                "Codex 聚合模型路由缺少供应商: {request_model}"
            )));
        }

        let mut target_provider = self
            .db
            .get_provider_by_id(target_provider_id, app_type)?
            .filter(|provider| !provider.is_codex_aggregate())
            .ok_or_else(|| {
                AppError::Message(format!(
                    "Codex 聚合模型 {request_model} 指向不存在的供应商: {target_provider_id}"
                ))
            })?;

        // `/models` 动态发现的模型只保存在聚合 Provider 中。给本次请求使用的真实
        // Provider 克隆补一个 request-local catalog 条目，避免 Chat/Anthropic 转换链
        // 把用户在 Codex 下拉列表选中的模型覆盖成该 Provider 的默认 model。
        let target_has_selected_model = target_provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .is_some_and(|models| {
                models
                    .iter()
                    .any(|entry| entry.get("model").and_then(Value::as_str) == Some(upstream_model))
            });
        let root = target_provider
            .settings_config
            .as_object_mut()
            .ok_or_else(|| {
                AppError::Message(format!(
                    "Codex 目标供应商配置格式错误: {target_provider_id}"
                ))
            })?;
        root.insert(
            crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY.to_string(),
            serde_json::json!(upstream_model),
        );
        if !target_has_selected_model {
            let catalog = root
                .entry("modelCatalog")
                .or_insert_with(|| serde_json::json!({ "models": [] }));
            let models = catalog
                .get_mut("models")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| {
                    AppError::Message(format!(
                        "Codex 目标供应商 modelCatalog 格式错误: {target_provider_id}"
                    ))
                })?;
            models.push(serde_json::json!({ "model": upstream_model }));
        }
        Ok(Some(target_provider))
    }

    fn resolve_codex_aggregate_route(
        current_provider: &Provider,
        request_model: &str,
    ) -> Result<(String, String), AppError> {
        let routes = current_provider
            .settings_config
            .get("codexAggregateRoutes")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AppError::Message(format!("Codex 聚合模型未配置路由: {request_model}"))
            })?;

        let route = Self::find_codex_aggregate_route(routes, request_model).ok_or_else(|| {
            AppError::Message(format!("Codex 聚合模型未配置路由: {request_model}"))
        })?;

        Self::codex_aggregate_route_target(request_model, route.0, route.1)
    }

    fn find_codex_aggregate_route<'a>(
        routes: &'a serde_json::Map<String, Value>,
        request_model: &str,
    ) -> Option<(&'a str, &'a Value)> {
        routes
            .get_key_value(request_model)
            .map(|(route_model, route)| (route_model.as_str(), route))
            .or_else(|| {
                routes.iter().find_map(|(route_model, route)| {
                    (Self::codex_aggregate_upstream_model(route_model, route)
                        == Some(request_model))
                    .then_some((route_model.as_str(), route))
                })
            })
    }

    /// 从当前启用的聚合模型目录中生成一次性 compact 降级链。
    ///
    /// 优先级：Luna → Flash → 目录顺序。目录项没有对应路由时跳过；旧数据没有
    /// modelCatalog 时使用路由表顺序。
    fn codex_aggregate_compact_fallback_routes<'a>(
        current_provider: &'a Provider,
        routes: &'a serde_json::Map<String, Value>,
    ) -> Vec<(&'a str, &'a Value)> {
        let catalog_models = current_provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array);
        let mut selected = Vec::new();
        let mut seen = HashSet::new();

        if let Some(catalog_models) = catalog_models {
            for keyword in ["luna", "flash"] {
                for entry in catalog_models {
                    let Some(model) = Self::codex_catalog_model_id(entry) else {
                        continue;
                    };
                    if model.to_ascii_lowercase().contains(keyword) {
                        if let Some((route_model, route)) = routes.get_key_value(model) {
                            if seen.insert(route_model.as_str()) {
                                selected.push((route_model.as_str(), route));
                            }
                        }
                    }
                }
            }

            for entry in catalog_models {
                let Some(model) = Self::codex_catalog_model_id(entry) else {
                    continue;
                };
                if let Some((route_model, route)) = routes.get_key_value(model) {
                    if seen.insert(route_model.as_str()) {
                        selected.push((route_model.as_str(), route));
                    }
                }
            }
        }

        for (route_model, route) in routes {
            if seen.insert(route_model.as_str()) {
                selected.push((route_model.as_str(), route));
            }
        }
        selected
    }

    fn codex_catalog_model_id(entry: &Value) -> Option<&str> {
        entry
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .or_else(|| {
                ["model", "slug", "id", "name"]
                    .iter()
                    .find_map(|key| entry.get(*key).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
            })
    }

    fn codex_aggregate_upstream_model<'a>(
        route_model: &'a str,
        route: &'a Value,
    ) -> Option<&'a str> {
        if route.as_str().is_some() {
            return Some(route_model);
        }
        route
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }

    fn codex_aggregate_route_target(
        request_model: &str,
        route_model: &str,
        route: &Value,
    ) -> Result<(String, String), AppError> {
        let (target_provider_id, upstream_model) = if let Some(provider_id) = route.as_str() {
            (provider_id.trim().to_string(), route_model.to_string())
        } else {
            let provider_id = route
                .get("providerId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|provider_id| !provider_id.is_empty())
                .ok_or_else(|| {
                    AppError::Message(format!("Codex 聚合模型路由缺少供应商: {request_model}"))
                })?;
            let upstream_model = route
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .ok_or_else(|| {
                    AppError::Message(format!("Codex 聚合模型路由缺少真实模型: {request_model}"))
                })?;
            (provider_id.to_string(), upstream_model.to_string())
        };
        Ok((target_provider_id, upstream_model))
    }

    fn resolve_claude_route_target(
        &self,
        app_type: &str,
        request_body: &Value,
    ) -> Result<Option<String>, AppError> {
        if app_type != AppType::Claude.as_str() {
            return Ok(None);
        }

        let Some(current_provider_id) = self.resolve_current_provider_id(app_type) else {
            return Ok(None);
        };

        let Some(current_provider) = self.db.get_provider_by_id(&current_provider_id, app_type)?
        else {
            return Ok(None);
        };

        let request_model = request_body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("");

        let model_mapping = ModelMapping::from_provider(&current_provider);

        // 从当前供应商的 routing 选择目标供应商
        let target_provider_id = current_provider
            .meta
            .as_ref()
            .and_then(|meta| meta.claude_model_routing.as_ref())
            .and_then(|routing| routing.resolve_provider_id(request_model, &model_mapping))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);

        match target_provider_id {
            Some(id) => Ok(Some(id)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::provider::{AuthBinding, AuthBindingSource, ClaudeModelRouting, ProviderMeta};
    use serde_json::json;
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    fn managed_codex_official(id: &str, account_id: &str) -> Provider {
        let mut provider = Provider::with_id(
            id.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            auth_binding: Some(AuthBinding {
                source: AuthBindingSource::ManagedAccount,
                auth_provider: Some("codex_oauth".to_string()),
                account_id: Some(account_id.to_string()),
            }),
            ..Default::default()
        });
        provider
    }

    struct TempHome {
        #[allow(dead_code)]
        dir: TempDir,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        original_test_home: Option<String>,
    }

    impl TempHome {
        fn new() -> Self {
            let dir = TempDir::new().expect("failed to create temp home");
            let original_home = env::var("HOME").ok();
            let original_userprofile = env::var("USERPROFILE").ok();
            let original_test_home = env::var("CC_SWITCH_TEST_HOME").ok();

            env::set_var("HOME", dir.path());
            env::set_var("USERPROFILE", dir.path());
            env::set_var("CC_SWITCH_TEST_HOME", dir.path());
            crate::settings::reload_settings().expect("reload settings");

            Self {
                dir,
                original_home,
                original_userprofile,
                original_test_home,
            }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            match &self.original_home {
                Some(value) => env::set_var("HOME", value),
                None => env::remove_var("HOME"),
            }

            match &self.original_userprofile {
                Some(value) => env::set_var("USERPROFILE", value),
                None => env::remove_var("USERPROFILE"),
            }

            match &self.original_test_home {
                Some(value) => env::set_var("CC_SWITCH_TEST_HOME", value),
                None => env::remove_var("CC_SWITCH_TEST_HOME"),
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_provider_router_creation() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let router = ProviderRouter::new(db);

        let breaker = router.get_or_create_circuit_breaker("claude:test").await;
        assert!(breaker.allow_request().await.allowed);
    }

    #[tokio::test]
    #[serial]
    async fn test_failover_disabled_uses_current_provider() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();
        db.add_to_failover_queue("claude", "b").unwrap();

        let router = ProviderRouter::new(db.clone());
        let providers = router.select_providers("claude").await.unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "a");
    }

    #[tokio::test]
    #[serial]
    async fn test_failover_enabled_uses_queue_order_ignoring_current() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        // 设置 sort_index 来控制顺序：b=1, a=2
        let mut provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        provider_a.sort_index = Some(2);
        let mut provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);
        provider_b.sort_index = Some(1);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();

        db.add_to_failover_queue("claude", "b").unwrap();
        db.add_to_failover_queue("claude", "a").unwrap();

        // 启用自动故障转移（使用新的 proxy_config API）
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());
        let providers = router.select_providers("claude").await.unwrap();

        assert_eq!(providers.len(), 2);
        // 故障转移开启时：仅按队列顺序选择（忽略当前供应商）
        assert_eq!(providers[0].id, "b");
        assert_eq!(providers[1].id, "a");
    }

    #[tokio::test]
    #[serial]
    async fn test_failover_enabled_uses_queue_only_even_if_current_not_in_queue() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        let mut provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);
        provider_b.sort_index = Some(1);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();

        // 只把 b 加入故障转移队列（模拟“当前供应商不在队列里”的常见配置）
        db.add_to_failover_queue("claude", "b").unwrap();

        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());
        let providers = router.select_providers("claude").await.unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "b");
    }

    #[tokio::test]
    #[serial]
    async fn codex_official_current_stays_single_route_when_failover_is_stale() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let official = managed_codex_official("official-a", "account-a");
        let fallback = Provider::with_id(
            "fallback".to_string(),
            "Fallback".to_string(),
            json!({}),
            None,
        );
        db.save_provider("codex", &official).unwrap();
        db.save_provider("codex", &fallback).unwrap();
        db.set_current_provider("codex", &official.id).unwrap();
        db.add_to_failover_queue("codex", &fallback.id).unwrap();

        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let providers = ProviderRouter::new(db)
            .select_providers("codex")
            .await
            .unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, official.id);
    }

    #[tokio::test]
    #[serial]
    async fn stale_codex_official_queue_entries_are_not_retry_targets() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let current = Provider::with_id(
            "third-party".to_string(),
            "Third Party".to_string(),
            json!({}),
            None,
        );
        let official = managed_codex_official("official-a", "account-a");
        let fallback = Provider::with_id(
            "fallback".to_string(),
            "Fallback".to_string(),
            json!({}),
            None,
        );
        db.save_provider("codex", &current).unwrap();
        db.save_provider("codex", &official).unwrap();
        db.save_provider("codex", &fallback).unwrap();
        db.set_current_provider("codex", &current.id).unwrap();
        db.add_to_failover_queue("codex", &official.id).unwrap();
        db.add_to_failover_queue("codex", &fallback.id).unwrap();

        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let providers = ProviderRouter::new(db)
            .select_providers("codex")
            .await
            .unwrap();
        assert_eq!(
            providers
                .iter()
                .map(|provider| provider.id.as_str())
                .collect::<Vec<_>>(),
            vec!["fallback"]
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_select_providers_does_not_consume_half_open_permit() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        db.update_circuit_breaker_config(&CircuitBreakerConfig {
            failure_threshold: 1,
            timeout_seconds: 0,
            ..Default::default()
        })
        .await
        .unwrap();

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();

        db.add_to_failover_queue("claude", "a").unwrap();
        db.add_to_failover_queue("claude", "b").unwrap();

        // 启用自动故障转移（使用新的 proxy_config API）
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());

        router
            .record_result("b", "claude", false, false, Some("fail".to_string()))
            .await
            .unwrap();

        let providers = router.select_providers("claude").await.unwrap();
        assert_eq!(providers.len(), 2);

        assert!(router.allow_provider_request("b", "claude").await.allowed);
    }

    #[tokio::test]
    #[serial]
    async fn test_release_permit_neutral_frees_half_open_slot() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        // 配置熔断器：1 次失败即熔断，0 秒超时立即进入 HalfOpen
        db.update_circuit_breaker_config(&CircuitBreakerConfig {
            failure_threshold: 1,
            timeout_seconds: 0,
            ..Default::default()
        })
        .await
        .unwrap();

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        db.save_provider("claude", &provider_a).unwrap();
        db.add_to_failover_queue("claude", "a").unwrap();

        // 启用自动故障转移
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());

        // 触发熔断：1 次失败
        router
            .record_result("a", "claude", false, false, Some("fail".to_string()))
            .await
            .unwrap();

        // 第一次请求：获取 HalfOpen 探测名额
        let first = router.allow_provider_request("a", "claude").await;
        assert!(first.allowed);
        assert!(first.used_half_open_permit);

        // 第二次请求应被拒绝（名额已被占用）
        let second = router.allow_provider_request("a", "claude").await;
        assert!(!second.allowed);

        // 使用 release_permit_neutral 释放名额（不影响健康统计）
        router
            .release_permit_neutral("a", "claude", first.used_half_open_permit)
            .await;

        // 第三次请求应被允许（名额已释放）
        let third = router.allow_provider_request("a", "claude").await;
        assert!(third.allowed);
        assert!(third.used_half_open_permit);
    }

    #[tokio::test]
    #[serial]
    async fn codex_aggregate_routes_selected_model_to_real_provider() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut aggregate = Provider::with_id(
            "codex-multi-provider".to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "codexAggregateRoutes": {
                    "gpt-5.6-sol": {
                        "providerId": "codex-official",
                        "model": "gpt-5.6-sol"
                    },
                    "qwen3.8-max/dashscope": {
                        "providerId": "dashscope",
                        "model": "qwen3.8-max"
                    }
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        let official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        let dashscope = Provider::with_id(
            "dashscope".to_string(),
            "DashScope".to_string(),
            json!({}),
            None,
        );

        db.save_provider("codex", &aggregate).unwrap();
        db.save_provider("codex", &official).unwrap();
        db.save_provider("codex", &dashscope).unwrap();
        db.set_current_provider("codex", "codex-multi-provider")
            .unwrap();

        let router = ProviderRouter::new(db);
        let (providers, route_applied) = router
            .select_providers_for_request("codex", &json!({"model": "qwen3.8-max/dashscope"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "dashscope");
        assert_eq!(
            providers[0]
                .settings_config
                .pointer("/modelCatalog/models/0/model")
                .and_then(Value::as_str),
            Some("qwen3.8-max")
        );
        assert_eq!(
            providers[0]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("qwen3.8-max")
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_aggregate_bare_model_keeps_exact_official_route() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut aggregate = Provider::with_id(
            "codex-multi-provider".to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "codexAggregateRoutes": {
                    "gpt-5.6-luna": {
                        "providerId": "codex-official",
                        "model": "gpt-5.6-luna"
                    },
                    "gpt-5.6-luna/token-free": {
                        "providerId": "token-free",
                        "model": "gpt-5.6-luna"
                    }
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        let official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        let token_free = Provider::with_id(
            "token-free".to_string(),
            "token-free".to_string(),
            json!({}),
            None,
        );

        db.save_provider("codex", &aggregate).unwrap();
        db.save_provider("codex", &official).unwrap();
        db.save_provider("codex", &token_free).unwrap();
        db.set_current_provider("codex", "codex-multi-provider")
            .unwrap();

        let router = ProviderRouter::new(db);
        let (providers, route_applied) = router
            .select_providers_for_request("codex", &json!({"model": "gpt-5.6-luna"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "codex-official");
        assert_eq!(
            providers[0]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("gpt-5.6-luna")
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_aggregate_bare_model_falls_back_to_first_upstream_match() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut aggregate = Provider::with_id(
            "codex-multi-provider".to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "codexAggregateRoutes": {
                    "gpt-5.6-luna/token-free": {
                        "providerId": "token-free",
                        "model": "gpt-5.6-luna"
                    },
                    "gpt-5.6-luna/other": {
                        "providerId": "other",
                        "model": "gpt-5.6-luna"
                    }
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        let token_free = Provider::with_id(
            "token-free".to_string(),
            "token-free".to_string(),
            json!({}),
            None,
        );
        let other = Provider::with_id("other".to_string(), "other".to_string(), json!({}), None);

        db.save_provider("codex", &aggregate).unwrap();
        db.save_provider("codex", &token_free).unwrap();
        db.save_provider("codex", &other).unwrap();
        db.set_current_provider("codex", "codex-multi-provider")
            .unwrap();

        let router = ProviderRouter::new(db);
        let (providers, route_applied) = router
            .select_providers_for_request("codex", &json!({"model": "gpt-5.6-luna"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "token-free");
        assert_eq!(
            providers[0]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("gpt-5.6-luna")
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_aggregate_compact_falls_back_from_retired_provider_alias() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut aggregate = Provider::with_id(
            "codex-multi-provider".to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "gpt-5.5" },
                        { "model": "deepseek-v4-flash-0731/dashscope" },
                        { "model": "gpt-5.6-luna" }
                    ]
                },
                "codexAggregateRoutes": {
                    "gpt-5.5": {
                        "providerId": "codex-official",
                        "model": "gpt-5.5"
                    },
                    "deepseek-v4-flash-0731/dashscope": {
                        "providerId": "dashscope",
                        "model": "deepseek-v4-flash-0731"
                    },
                    "gpt-5.6-luna": {
                        "providerId": "codex-official",
                        "model": "gpt-5.6-luna"
                    }
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        let official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        let dashscope = Provider::with_id(
            "dashscope".to_string(),
            "dashscope".to_string(),
            json!({}),
            None,
        );

        db.save_provider("codex", &aggregate).unwrap();
        db.save_provider("codex", &official).unwrap();
        db.save_provider("codex", &dashscope).unwrap();
        db.set_current_provider("codex", "codex-multi-provider")
            .unwrap();

        let router = ProviderRouter::new(db);
        let (providers, route_applied) = router
            .select_providers_for_compact_request("codex", &json!({"model": "token-free/gpt-5.5"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 3);
        assert_eq!(providers[0].id, "codex-official");
        assert_eq!(
            providers[0]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("gpt-5.6-luna")
        );
        assert_eq!(providers[1].id, "dashscope");
        assert_eq!(
            providers[1]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("deepseek-v4-flash-0731")
        );
        assert_eq!(
            providers[2]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("gpt-5.5")
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_aggregate_compact_prefers_flash_when_luna_is_not_enabled() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut aggregate = Provider::with_id(
            "codex-multi-provider".to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "gpt-5.5" },
                        { "model": "deepseek-v4-flash-0731/dashscope" }
                    ]
                },
                "codexAggregateRoutes": {
                    "gpt-5.5": {
                        "providerId": "codex-official",
                        "model": "gpt-5.5"
                    },
                    "deepseek-v4-flash-0731/dashscope": {
                        "providerId": "dashscope",
                        "model": "deepseek-v4-flash-0731"
                    }
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        let official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        let dashscope = Provider::with_id(
            "dashscope".to_string(),
            "dashscope".to_string(),
            json!({}),
            None,
        );

        db.save_provider("codex", &aggregate).unwrap();
        db.save_provider("codex", &official).unwrap();
        db.save_provider("codex", &dashscope).unwrap();
        db.set_current_provider("codex", "codex-multi-provider")
            .unwrap();

        let router = ProviderRouter::new(db);
        let (providers, route_applied) = router
            .select_providers_for_compact_request("codex", &json!({"model": "retired/model"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].id, "dashscope");
        assert_eq!(
            providers[0]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("deepseek-v4-flash-0731")
        );
        assert_eq!(
            providers[1]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .and_then(Value::as_str),
            Some("gpt-5.5")
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_aggregate_regular_request_rejects_retired_provider_alias() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut aggregate = Provider::with_id(
            "codex-multi-provider".to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "codexAggregateRoutes": {
                    "gpt-5.5": {
                        "providerId": "codex-official",
                        "model": "gpt-5.5"
                    }
                }
            }),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &aggregate).unwrap();
        db.set_current_provider("codex", "codex-multi-provider")
            .unwrap();

        let router = ProviderRouter::new(db);
        let error = router
            .select_providers_for_request("codex", &json!({"model": "token-free/gpt-5.5"}))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Codex 聚合模型未配置路由: token-free/gpt-5.5"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_claude_model_routing_uses_only_target_when_failover_disabled() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        provider_a.meta = Some(ProviderMeta {
            claude_model_routing: Some(ClaudeModelRouting {
                sonnet_provider_id: Some("b".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();

        let router = ProviderRouter::new(db.clone());
        let (providers, route_applied) = router
            .select_providers_for_request("claude", &json!({"model": "claude-sonnet-4-6"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "b");
    }

    #[tokio::test]
    #[serial]
    async fn test_claude_model_routing_uses_fable_target() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        provider_a.meta = Some(ProviderMeta {
            claude_model_routing: Some(ClaudeModelRouting {
                fable_provider_id: Some("b".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();

        let router = ProviderRouter::new(db.clone());
        let (providers, route_applied) = router
            .select_providers_for_request("claude", &json!({"model": "claude-fable-5[1m]"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "b");
    }

    #[tokio::test]
    #[serial]
    async fn test_claude_model_routing_still_uses_target_when_failover_chain_is_all_open() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let mut provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        provider_a.meta = Some(ProviderMeta {
            claude_model_routing: Some(ClaudeModelRouting {
                sonnet_provider_id: Some("b".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);
        let provider_c =
            Provider::with_id("c".to_string(), "Provider C".to_string(), json!({}), None);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.save_provider("claude", &provider_c).unwrap();
        db.set_current_provider("claude", "a").unwrap();
        db.add_to_failover_queue("claude", "a").unwrap();
        db.add_to_failover_queue("claude", "c").unwrap();

        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        config.circuit_failure_threshold = 1;
        config.circuit_timeout_seconds = 60;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());

        router
            .record_result("a", "claude", false, false, Some("fail-a".to_string()))
            .await
            .unwrap();
        router
            .record_result("c", "claude", false, false, Some("fail-c".to_string()))
            .await
            .unwrap();

        let (providers, route_applied) = router
            .select_providers_for_request("claude", &json!({"model": "claude-sonnet-4-6"}))
            .await
            .unwrap();

        assert!(route_applied);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "b");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn aggregate_standalone_uses_enabled_official_without_chat_model_mapping() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let mut aggregate = Provider::with_id(
            "aggregate".into(),
            "aggregate".into(),
            json!({"codexAggregateRoutes":{"chat/third":{"providerId":"third","model":"chat"},"gpt-official":{"providerId":"codex-official","model":"gpt-official"}}}),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".into()),
            ..Default::default()
        });
        db.save_provider("codex", &aggregate).unwrap();
        db.save_provider(
            "codex",
            &Provider::with_id("codex-official".into(), "official".into(), json!({}), None),
        )
        .unwrap();
        db.set_current_provider("codex", "aggregate").unwrap();
        let router = ProviderRouter::new(db.clone());
        for body in [json!({}), json!({"model":"image-model"})] {
            let (providers, routed) = router
                .select_providers_for_standalone_request(&body)
                .await
                .unwrap();
            assert!(routed);
            assert_eq!(providers.len(), 1);
            assert_eq!(providers[0].id, "codex-official");
            assert!(providers[0]
                .settings_config
                .get(crate::services::codex_aggregation::CODEX_AGGREGATE_UPSTREAM_MODEL_KEY)
                .is_none());
        }
        aggregate.settings_config["codexAggregateRoutes"]
            .as_object_mut()
            .unwrap()
            .remove("gpt-official");
        db.save_provider("codex", &aggregate).unwrap();
        assert!(router
            .select_providers_for_standalone_request(&json!({}))
            .await
            .is_err());
    }
}
