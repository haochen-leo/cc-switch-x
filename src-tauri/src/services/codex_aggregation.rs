use crate::app_config::AppType;
use crate::codex_config::CODEX_OFFICIAL_CATALOG_ENTRY_FIELD;
use crate::database::{Database, CODEX_OFFICIAL_PROVIDER_ID};
use crate::provider::{Provider, ProviderMeta};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;

pub const CODEX_AGGREGATE_PROVIDER_ID: &str = "codex-multi-provider";
pub const CODEX_AGGREGATE_PREVIOUS_PROVIDER_SETTING: &str = "codex_aggregate_previous_provider";
pub const CODEX_AGGREGATE_PREVIOUS_TAKEOVER_SETTING: &str = "codex_aggregate_previous_takeover";
pub const CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING: &str = "codex_aggregate_source_providers";
pub const CODEX_AGGREGATE_UPSTREAM_MODEL_KEY: &str = "codexAggregateUpstreamModel";
pub const CODEX_AGGREGATE_MODELS_CACHE_HASH_SETTING: &str = "codex_aggregate_models_cache_hash";
const CODEX_OFFICIAL_MODELS_CACHE_FILENAME: &str = "codex-official-models-cache.json";
/// 最近一次官方模型目录在线刷新结果（启动或手动触发），透传到多模型面板。
pub const CODEX_AGGREGATE_OFFICIAL_CATALOG_REFRESH_SETTING: &str =
    "codex_aggregate_official_catalog_refresh";
/// 模型级过滤（排除列表）：{ 供应商ID: [排除的上游模型ID...] }。
/// 采用排除而非白名单：默认全收，供应商后续新增的模型自动进入目录，不会被静默漏掉。
pub const CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING: &str = "codex_aggregate_model_excludes";

/// 聚合目录成功重建后，把当前官方目录源的 hash 记到 DB，
/// 作为下次刷新时的发布基线；只记录本次构建实际消费的快照。
pub fn record_models_cache_hash(db: &Database, hash: Option<&str>) {
    if let Some(hash) = hash {
        let _ = db.set_setting(CODEX_AGGREGATE_MODELS_CACHE_HASH_SETTING, hash);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexOfficialModelsCache {
    fetched_at: String,
    client_version: String,
    #[serde(default)]
    account_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    models: Vec<Value>,
}

fn codex_official_models_cache_path() -> std::path::PathBuf {
    crate::config::get_app_config_dir().join(CODEX_OFFICIAL_MODELS_CACHE_FILENAME)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAggregationSourceProvider {
    pub provider_id: String,
    pub name: String,
    pub official: bool,
    pub selected: bool,
    pub conversion_required: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAggregationSourceModel {
    pub model: String,
    pub display_name: String,
}

/// 官方模型目录最近一次在线刷新结果（启动或手动触发）。
/// 持久化在 settings 表，随聚合状态透传给面板，用于区分
/// "刷新成功且更新"、"刷新成功但目录无变化"、"刷新失败"三种情况。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexOfficialCatalogRefresh {
    pub at: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub model_count: usize,
}

/// 记录一次官方目录在线刷新结果。写设置失败时静默跳过（不影响刷新本身）。
fn record_official_catalog_refresh(
    db: &Database,
    outcome: &str,
    detail: Option<String>,
    model_count: usize,
) {
    let info = CodexOfficialCatalogRefresh {
        at: chrono::Local::now().to_rfc3339(),
        outcome: outcome.to_string(),
        detail,
        model_count,
    };
    if let Ok(raw) = serde_json::to_string(&info) {
        let _ = db.set_setting(CODEX_AGGREGATE_OFFICIAL_CATALOG_REFRESH_SETTING, &raw);
    }
}

/// 读取最近一次官方目录在线刷新结果（无记录或格式错误时返回 None）。
pub fn read_official_catalog_refresh(db: &Database) -> Option<CodexOfficialCatalogRefresh> {
    db.get_setting(CODEX_AGGREGATE_OFFICIAL_CATALOG_REFRESH_SETTING)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
}

/// 单家来源供应商的可过滤模型列表（模型过滤选择器用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAggregationSourceModels {
    pub provider_id: String,
    pub provider_name: String,
    pub official: bool,
    pub selected: bool,
    pub models: Vec<CodexAggregationSourceModel>,
    pub excluded_models: Vec<String>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAggregationStatus {
    pub enabled: bool,
    pub provider_id: String,
    pub model_count: usize,
    pub source_provider_count: usize,
    pub selected_provider_ids: Vec<String>,
    pub source_providers: Vec<CodexAggregationSourceProvider>,
    /// 各来源供应商当前排除的模型（上游模型 ID），键为供应商 ID。
    pub model_excludes: HashMap<String, Vec<String>>,
    pub warnings: Vec<String>,
    /// 最近一次官方目录在线刷新结果（启动或手动），无记录时为 None。
    pub official_catalog_refresh: Option<CodexOfficialCatalogRefresh>,
}

impl CodexAggregationStatus {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            provider_id: CODEX_AGGREGATE_PROVIDER_ID.to_string(),
            model_count: 0,
            source_provider_count: 0,
            selected_provider_ids: Vec::new(),
            source_providers: Vec::new(),
            model_excludes: HashMap::new(),
            warnings: Vec::new(),
            official_catalog_refresh: None,
        }
    }
}

pub struct CodexAggregationBuild {
    pub provider: Provider,
    pub model_count: usize,
    pub source_provider_count: usize,
    pub selected_provider_ids: Vec<String>,
    pub source_providers: Vec<CodexAggregationSourceProvider>,
    pub warnings: Vec<String>,
    /// 本次构建实际消费的官方快照，不能在发布完成后重读文件作为基线。
    pub official_catalog_hash: Option<String>,
}

/// 手动切换、停用接管和故障转移都不能绕过聚合的退出流程。
pub(crate) fn require_aggregation_off(
    db: &Database,
    app: &AppType,
) -> Result<(), crate::error::AppError> {
    if *app == AppType::Codex
        && crate::settings::get_effective_current_provider(db, app)?.as_deref()
            == Some(CODEX_AGGREGATE_PROVIDER_ID)
    {
        return Err(crate::error::AppError::Message(
            "请先关闭 Codex 多模型聚合，再执行此操作".into(),
        ));
    }
    Ok(())
}

fn read_configured_source_provider_ids(db: &Database) -> Result<Option<HashSet<String>>, String> {
    let Some(raw) = db
        .get_setting(CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING)
        .map_err(|error| format!("读取 Codex 聚合来源设置失败: {error}"))?
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };

    let ids = serde_json::from_str::<Vec<String>>(&raw)
        .map_err(|error| format!("Codex 聚合来源设置格式错误: {error}"))?
        .into_iter()
        .map(|provider_id| provider_id.trim().to_string())
        .filter(|provider_id| !provider_id.is_empty())
        .collect::<HashSet<_>>();

    Ok(Some(ids))
}

fn real_codex_source_providers(providers: impl IntoIterator<Item = Provider>) -> Vec<Provider> {
    providers
        .into_iter()
        .filter(|provider| !provider.is_codex_aggregate())
        .collect()
}

fn resolve_selected_provider_ids(
    providers: &[Provider],
    configured: Option<&HashSet<String>>,
) -> HashSet<String> {
    let all_provider_ids = providers
        .iter()
        .map(|provider| provider.id.clone())
        .collect::<HashSet<_>>();
    // 只有从未设置或显式全选（空字符串）才允许自动纳入新供应商。
    match configured {
        Some(ids) => ids.intersection(&all_provider_ids).cloned().collect(),
        None => all_provider_ids,
    }
}

fn source_provider_statuses(
    providers: &[Provider],
    selected_provider_ids: &HashSet<String>,
) -> Vec<CodexAggregationSourceProvider> {
    providers
        .iter()
        .map(|provider| CodexAggregationSourceProvider {
            provider_id: provider.id.clone(),
            name: provider.name.clone(),
            official: provider.id == CODEX_OFFICIAL_PROVIDER_ID,
            selected: selected_provider_ids.contains(&provider.id),
            conversion_required: provider_requires_protocol_conversion(provider),
        })
        .collect()
}

fn provider_requires_protocol_conversion(provider: &Provider) -> bool {
    crate::proxy::providers::codex_provider_uses_chat_completions(provider)
        || crate::proxy::providers::codex_provider_uses_anthropic(provider)
}

pub fn codex_aggregation_source_providers(
    db: &Database,
) -> Result<Vec<CodexAggregationSourceProvider>, String> {
    let providers = real_codex_source_providers(
        db.get_all_providers(AppType::Codex.as_str())
            .map_err(|error| format!("读取 Codex 供应商失败: {error}"))?
            .into_values(),
    );
    let configured = read_configured_source_provider_ids(db)?;
    let selected = resolve_selected_provider_ids(&providers, configured.as_ref());
    Ok(source_provider_statuses(&providers, &selected))
}

struct OfficialCatalogCredentials {
    access_token: String,
    chatgpt_account_id: String,
    account_identity: String,
}

fn catalog_account_identity(workspace: &str, user: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(workspace.as_bytes());
    hasher.update([0]);
    hasher.update(user.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn read_native_official_catalog_credentials() -> Result<OfficialCatalogCredentials, String> {
    let live = crate::codex_config::read_codex_live_settings()
        .map_err(|error| format!("读取 Codex 官方登录失败: {error}"))?;
    let config_text = live.get("config").and_then(Value::as_str).unwrap_or("");
    if crate::codex_config::codex_config_auth_store_mode(config_text)
        != crate::codex_config::CodexAuthStoreMode::File
    {
        return Err("Codex 官方登录未使用 auth.json 文件存储，跳过启动模型刷新".to_string());
    }
    let auth = live
        .get("auth")
        .filter(|auth| crate::codex_config::codex_auth_has_openai_account_material(auth))
        .ok_or_else(|| "Codex auth.json 中没有可用的 ChatGPT 登录".to_string())?;
    let access_token = auth
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "Codex auth.json 缺少 access_token".to_string())?
        .to_string();
    let chatgpt_account_id = auth
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
        .ok_or_else(|| "Codex auth.json 缺少 ChatGPT account_id".to_string())?
        .to_string();
    let user = auth
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .and_then(crate::codex_config::extract_codex_id_token_user_identity)
        .ok_or_else(|| "Codex 官方登录缺少可识别的用户身份".to_string())?;
    Ok(OfficialCatalogCredentials {
        account_identity: catalog_account_identity(&chatgpt_account_id, &user),
        access_token,
        chatgpt_account_id,
    })
}

async fn official_catalog_credentials(
    official: &Provider,
    oauth_manager: &crate::proxy::providers::codex_oauth_auth::CodexOAuthManager,
) -> Result<OfficialCatalogCredentials, String> {
    let managed_account_id = official
        .meta
        .as_ref()
        .and_then(|meta| meta.managed_account_id_for("codex_oauth"))
        .map(|account_id| account_id.trim().to_string())
        .filter(|account_id| !account_id.is_empty());
    let Some(managed_account_id) = managed_account_id else {
        return read_native_official_catalog_credentials();
    };

    let (access_token, id_token) = oauth_manager
        .get_valid_token_and_id_token_for_account(&managed_account_id)
        .await
        .map_err(|error| format!("Codex OAuth token 不可用: {error}"))?;
    let chatgpt_account_id = oauth_manager
        .chatgpt_account_id_for_account(&managed_account_id)
        .await
        .map_err(|error| format!("读取 Codex OAuth workspace 失败: {error}"))?;
    let user = id_token
        .as_deref()
        .and_then(crate::codex_config::extract_codex_id_token_user_identity)
        .ok_or_else(|| "Codex OAuth 缺少可识别的用户身份".to_string())?;
    Ok(OfficialCatalogCredentials {
        account_identity: catalog_account_identity(&chatgpt_account_id, &user),
        access_token,
        chatgpt_account_id,
    })
}

fn save_official_catalog_cache(
    client_version: String,
    account_identity: String,
    catalog: crate::services::codex_oauth_models::CodexOAuthModelCatalog,
) -> Result<bool, String> {
    let accepted = catalog
        .models
        .iter()
        .filter(|entry| {
            !model_entry_is_explicitly_unavailable(entry)
                && catalog_model_id(entry).is_some_and(|model| is_official_codex_model_id(&model))
        })
        .count();
    if accepted == 0 {
        return Err("官方模型目录没有可用的 Codex 模型，已保留旧缓存".to_string());
    }

    let path = codex_official_models_cache_path();
    let updated = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<CodexOfficialModelsCache>(&raw).ok())
        .is_none_or(|existing| {
            existing.account_identity != account_identity || existing.models != catalog.models
        });

    let cache = CodexOfficialModelsCache {
        fetched_at: chrono::Utc::now().to_rfc3339(),
        client_version,
        account_identity,
        etag: catalog.etag,
        models: catalog.models,
    };
    crate::config::write_json_file(&path, &cache)
        .map_err(|error| format!("写入 CC Switch 官方模型缓存失败: {error}"))?;
    Ok(updated)
}

fn should_refresh_official_catalog(status: &CodexAggregationStatus) -> bool {
    status.enabled
        && status
            .selected_provider_ids
            .iter()
            .any(|provider_id| provider_id == CODEX_OFFICIAL_PROVIDER_ID)
}

/// 在线拉取 OpenAI Official 模型目录并写入 CC Switch 缓存。
/// 返回 (缓存是否有变化, 目录模型数)。只更新 CC Switch 自己的缓存，
/// 不写 Codex 私有的 `models_cache.json`。
async fn fetch_and_save_official_catalog(
    db: &Database,
    oauth_manager: &crate::proxy::providers::codex_oauth_auth::CodexOAuthManager,
) -> Result<(bool, usize), String> {
    let official = db
        .get_provider_by_id(CODEX_OFFICIAL_PROVIDER_ID, AppType::Codex.as_str())
        .map_err(|error| format!("读取 OpenAI Official 供应商失败: {error}"))?
        .ok_or_else(|| "缺少 OpenAI Official 供应商".to_string())?;
    let credentials = official_catalog_credentials(&official, oauth_manager).await?;
    let client_version = tokio::task::spawn_blocking(resolve_official_catalog_version)
        .await
        .map_err(|error| format!("Codex 版本探测任务失败: {error}"))??;
    let catalog = crate::services::codex_oauth_models::fetch_model_catalog_with_token(
        &credentials.access_token,
        &credentials.chatgpt_account_id,
        &client_version,
    )
    .await?;

    let model_count = visible_official_models(&catalog.models).len();
    let updated =
        save_official_catalog_cache(client_version, credentials.account_identity, catalog)?;
    Ok((updated, model_count))
}

/// 只联网更新官方目录缓存，不重建或发布聚合目录。
pub async fn refresh_official_catalog_cache(
    db: &Database,
    oauth_manager: &crate::proxy::providers::codex_oauth_auth::CodexOAuthManager,
) -> Result<(bool, usize), String> {
    match fetch_and_save_official_catalog(db, oauth_manager).await {
        Ok((updated, model_count)) => {
            record_official_catalog_refresh(
                db,
                if updated { "updated" } else { "unchanged" },
                None,
                model_count,
            );
            Ok((updated, model_count))
        }
        Err(error) => {
            record_official_catalog_refresh(db, "failed", Some(error.clone()), 0);
            Err(error)
        }
    }
}

/// 多模型聚合启动时刷新一次 OpenAI Official 目录。
///
/// 只更新 CC Switch 自己的缓存，不写 Codex 私有的 `models_cache.json`；非聚合模式
/// 继续由 Codex 自己的在线刷新 worker 维护模型目录。刷新结果（更新/无变化/失败）
/// 记录到设置表，随聚合状态透传给面板。
pub async fn refresh_official_catalog_on_startup(
    proxy_service: &crate::services::ProxyService,
    db: &Database,
    oauth_manager: &crate::proxy::providers::codex_oauth_auth::CodexOAuthManager,
) -> Result<bool, String> {
    let status = proxy_service.get_codex_aggregation_status().await?;
    if !should_refresh_official_catalog(&status) {
        return Ok(false);
    }

    refresh_official_catalog_cache(db, oauth_manager)
        .await
        .map(|(updated, _)| updated)
}

/// 手动刷新 OpenAI Official 目录的结果（模型过滤选择器的刷新按钮）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexOfficialCatalogRefreshResult {
    pub updated: bool,
    pub model_count: usize,
    pub status: CodexAggregationStatus,
}

/// 手动刷新后检查发布基线；上次发布失败时，即使在线结果无变化也必须重试。
pub async fn refresh_official_catalog_manual(
    proxy_service: &crate::services::ProxyService,
    db: &Database,
    oauth_manager: &crate::proxy::providers::codex_oauth_auth::CodexOAuthManager,
) -> Result<CodexOfficialCatalogRefreshResult, String> {
    let (updated, model_count) = refresh_official_catalog_cache(db, oauth_manager).await?;

    let status = match publish_official_catalog_if_changed(proxy_service, db).await {
        Ok(status) => status,
        Err(error) => {
            record_official_catalog_refresh(db, "failed", Some(error.clone()), model_count);
            return Err(error);
        }
    };
    record_official_catalog_refresh(
        db,
        if updated { "updated" } else { "unchanged" },
        None,
        model_count,
    );
    let mut status = match status {
        Some(status) => status,
        None => proxy_service.get_codex_aggregation_status().await?,
    };
    status.official_catalog_refresh = read_official_catalog_refresh(db);
    Ok(CodexOfficialCatalogRefreshResult {
        updated,
        model_count,
        status,
    })
}

pub fn normalize_codex_aggregation_source_ids(
    db: &Database,
    requested_provider_ids: &[String],
) -> Result<Vec<String>, String> {
    let sources = codex_aggregation_source_providers(db)?;
    let available_ids = sources
        .iter()
        .map(|source| source.provider_id.as_str())
        .collect::<HashSet<_>>();
    let requested = requested_provider_ids
        .iter()
        .map(|provider_id| provider_id.trim())
        .filter(|provider_id| !provider_id.is_empty())
        .collect::<HashSet<_>>();

    if requested.is_empty() {
        return Err("Codex 多模型至少选择一个供应商".to_string());
    }
    if let Some(provider_id) = requested
        .iter()
        .find(|provider_id| !available_ids.contains(**provider_id))
    {
        return Err(format!("Codex 聚合来源供应商不存在: {provider_id}"));
    }

    Ok(sources
        .into_iter()
        .filter(|source| requested.contains(source.provider_id.as_str()))
        .map(|source| source.provider_id)
        .collect())
}

pub fn serialize_codex_aggregation_source_ids(
    db: &Database,
    selected_provider_ids: &[String],
) -> Result<String, String> {
    let all_provider_ids = codex_aggregation_source_providers(db)?
        .into_iter()
        .map(|source| source.provider_id)
        .collect::<Vec<_>>();
    if all_provider_ids == selected_provider_ids {
        return Ok(String::new());
    }
    serde_json::to_string(selected_provider_ids)
        .map_err(|error| format!("保存 Codex 聚合来源设置失败: {error}"))
}

fn read_model_excludes(db: &Database) -> Result<HashMap<String, HashSet<String>>, String> {
    let Some(raw) = db
        .get_setting(CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING)
        .map_err(|error| format!("读取 Codex 聚合模型过滤设置失败: {error}"))?
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(HashMap::new());
    };

    let raw_map = serde_json::from_str::<HashMap<String, Vec<String>>>(&raw)
        .map_err(|error| format!("Codex 聚合模型过滤设置格式错误: {error}"))?;

    Ok(raw_map
        .into_iter()
        .map(|(provider_id, models)| {
            (
                provider_id.trim().to_string(),
                models
                    .into_iter()
                    .map(|model| model.trim().to_string())
                    .filter(|model| !model.is_empty())
                    .collect::<HashSet<_>>(),
            )
        })
        .filter(|(provider_id, models)| !provider_id.is_empty() && !models.is_empty())
        .collect())
}

fn is_model_excluded(
    excludes: &HashMap<String, HashSet<String>>,
    provider_id: &str,
    model: &str,
) -> bool {
    excludes
        .get(provider_id)
        .is_some_and(|models| models.contains(model))
}

/// 某家来源供应商当前排除的模型列表（上游模型 ID，排序后返回，供过滤选择器回显）。
pub fn codex_aggregation_model_excludes(
    db: &Database,
    provider_id: &str,
) -> Result<Vec<String>, String> {
    let excludes = read_model_excludes(db)?;
    let mut models = excludes
        .get(provider_id)
        .map(|models| models.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    models.sort();
    Ok(models)
}

/// 全部来源供应商的排除列表（排序后），供聚合状态回显"已排除 N 个"。
pub fn codex_aggregation_all_model_excludes(
    db: &Database,
) -> Result<HashMap<String, Vec<String>>, String> {
    let excludes = read_model_excludes(db)?;
    Ok(excludes
        .into_iter()
        .map(|(provider_id, models)| {
            let mut models = models.into_iter().collect::<Vec<_>>();
            models.sort();
            (provider_id, models)
        })
        .collect())
}

/// 持久化某家来源供应商的排除列表；空列表则移除该家条目，全空时写空串
///（与来源供应商设置"空 = 默认全收"的约定一致）。
pub fn save_codex_aggregation_model_excludes(
    db: &Database,
    provider_id: &str,
    excluded_models: &[String],
) -> Result<(), String> {
    let mut excludes = read_model_excludes(db)?;
    let cleaned = excluded_models
        .iter()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .collect::<HashSet<_>>();
    if cleaned.is_empty() {
        excludes.remove(provider_id);
    } else {
        excludes.insert(provider_id.to_string(), cleaned);
    }

    if excludes.is_empty() {
        return db
            .set_setting(CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING, "")
            .map_err(|error| format!("保存 Codex 聚合模型过滤设置失败: {error}"));
    }
    let sorted: BTreeMap<String, Vec<String>> = excludes
        .into_iter()
        .map(|(provider_id, models)| {
            let mut models = models.into_iter().collect::<Vec<_>>();
            models.sort();
            (provider_id, models)
        })
        .collect();
    let serialized = serde_json::to_string(&sorted)
        .map_err(|error| format!("保存 Codex 聚合模型过滤设置失败: {error}"))?;
    db.set_setting(CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING, &serialized)
        .map_err(|error| format!("保存 Codex 聚合模型过滤设置失败: {error}"))
}

/// 单家来源供应商的模型列表，与聚合 build 同源：官方读当前账号的在线成功快照，
/// 第三方优先已存 modelCatalog、未配置时实时调用其 /models。供模型过滤选择器
/// 按家懒加载，避免一次探测全部供应商。
pub async fn codex_aggregation_source_models(
    db: &Database,
    provider_id: &str,
) -> Result<CodexAggregationSourceModels, String> {
    let providers = real_codex_source_providers(
        db.get_all_providers(AppType::Codex.as_str())
            .map_err(|error| format!("读取 Codex 供应商失败: {error}"))?
            .into_values(),
    );
    let provider = providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .cloned()
        .ok_or_else(|| format!("Codex 聚合来源供应商不存在: {provider_id}"))?;
    let configured = read_configured_source_provider_ids(db)?;
    let selected =
        resolve_selected_provider_ids(&providers, configured.as_ref()).contains(provider_id);
    let excluded_models = codex_aggregation_model_excludes(db, provider_id)?;

    let mut warning = None;
    let mut models = Vec::new();
    if provider.id == CODEX_OFFICIAL_PROVIDER_ID {
        match load_official_catalog(db).await {
            Ok(cache) => {
                let entries = visible_official_models(&cache.models);
                for entry in entries {
                    let Some(model) = catalog_model_id(&entry) else {
                        continue;
                    };
                    let display_name = entry
                        .get("displayName")
                        .or_else(|| entry.get("display_name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(&model)
                        .to_string();
                    models.push(CodexAggregationSourceModel {
                        model,
                        display_name,
                    });
                }
                if models.is_empty() {
                    warning = Some("官方模型缓存为空：请刷新官方模型目录".to_string());
                }
            }
            Err(error) => warning = Some(error),
        }
    } else {
        let loaded = load_provider_models(provider.clone()).await;
        warning = loaded.warning;
        for entry in loaded.models {
            let Some((model, entry)) = normalize_catalog_entry(entry, None) else {
                continue;
            };
            let display_name = entry
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&model)
                .to_string();
            models.push(CodexAggregationSourceModel {
                model,
                display_name,
            });
        }
    }

    Ok(CodexAggregationSourceModels {
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        official: provider.id == CODEX_OFFICIAL_PROVIDER_ID,
        selected,
        models,
        excluded_models,
        warning,
    })
}

/// 从真实 Codex Provider 与官方本地模型缓存生成一个统一 Provider。
///
/// 官方模型固定路由到内置 `codex-official`；第三方模型优先读取各 Provider 已保存的
/// `modelCatalog`，未配置目录时在线调用该 Provider 的 OpenAI-compatible `/models`。
pub async fn build_codex_aggregate_provider(
    db: &Database,
) -> Result<CodexAggregationBuild, String> {
    build_codex_aggregate_excluding(db, None).await
}

pub(crate) async fn build_codex_aggregate_excluding(
    db: &Database,
    excluded_id: Option<&str>,
) -> Result<CodexAggregationBuild, String> {
    let providers = db
        .get_all_providers(AppType::Codex.as_str())
        .map_err(|error| format!("读取 Codex 供应商失败: {error}"))?;
    let source_providers = real_codex_source_providers(
        providers
            .into_values()
            .filter(|provider| Some(provider.id.as_str()) != excluded_id),
    );
    let official = source_providers
        .iter()
        .find(|provider| provider.id == CODEX_OFFICIAL_PROVIDER_ID)
        .cloned()
        .ok_or_else(|| "缺少 OpenAI Official 供应商，无法创建 Codex 聚合入口".to_string())?;
    let configured = read_configured_source_provider_ids(db)?;
    let selected_provider_ids =
        resolve_selected_provider_ids(&source_providers, configured.as_ref());
    if selected_provider_ids.is_empty() {
        return Err("Codex 多模型至少需要一个来源，请先改选供应商或关闭聚合".into());
    }
    let source_provider_statuses =
        source_provider_statuses(&source_providers, &selected_provider_ids);
    let selected_provider_ids_in_order = source_provider_statuses
        .iter()
        .filter(|source| source.selected)
        .map(|source| source.provider_id.clone())
        .collect::<Vec<_>>();

    let third_party = source_providers
        .iter()
        .filter(|provider| {
            provider.id != CODEX_OFFICIAL_PROVIDER_ID
                && selected_provider_ids.contains(&provider.id)
        })
        .cloned()
        .collect::<Vec<_>>();
    let loaded = join_all(third_party.into_iter().map(load_provider_models)).await;

    let mut merged_models = Vec::new();
    let mut routes = Map::new();
    let mut source_provider_ids = HashSet::new();
    let mut warnings = Vec::new();
    let mut official_catalog_hash = None;
    let mut official_tool_modes = HashMap::new();
    let model_excludes = read_model_excludes(db)?;

    if selected_provider_ids.contains(CODEX_OFFICIAL_PROVIDER_ID) {
        // 缓存本身读不出来（缺失/为空/解析失败）才算"官方源为空"；用户主动把
        // 官方模型全部过滤掉是合法意图，走后面的 warning，不触发拒绝重建。
        let official_cache_empty = match load_official_catalog(db).await {
            Ok(cache) => {
                official_catalog_hash = Some(catalog_snapshot_hash(&cache));
                let official_models = visible_official_models(&cache.models);
                let cache_empty = official_models.is_empty();
                for entry in official_models {
                    let Some((model, entry)) = normalize_catalog_entry(entry, None) else {
                        continue;
                    };
                    if is_model_excluded(&model_excludes, CODEX_OFFICIAL_PROVIDER_ID, &model) {
                        continue;
                    }
                    let (catalog_model, entry) = namespace_catalog_entry(&official, &model, entry);
                    if let Some(tool_mode) = entry
                        .pointer("/officialCatalogEntry/tool_mode")
                        .and_then(Value::as_str)
                    {
                        official_tool_modes.insert(model.clone(), tool_mode.to_string());
                    }
                    if !routes.contains_key(&catalog_model) {
                        routes.insert(catalog_model, aggregate_route(&official.id, model.as_str()));
                        merged_models.push(entry);
                        source_provider_ids.insert(CODEX_OFFICIAL_PROVIDER_ID.to_string());
                    }
                }
                cache_empty
            }
            Err(error) => {
                warnings.push(error);
                true
            }
        };
        // 官方源读空时拒绝重建：否则残缺的聚合目录会顶掉现有官方路由，而
        // models_cache.json 回流一旦断裂就无法自愈（2026-09-03 事故）。确实不想聚合
        // 官方模型时，应把 OpenAI Official 从聚合来源中移除，而不是带着空源重建。
        if official_cache_empty {
            let detail = if warnings.is_empty() {
                "OpenAI Official 模型缓存为空".to_string()
            } else {
                warnings.join("；")
            };
            return Err(format!(
                "Codex 聚合官方源为空，已拒绝重建以保护现有目录。请刷新官方模型目录，或从聚合来源中移除 OpenAI Official。详情: {detail}"
            ));
        }
        if !source_provider_ids.contains(CODEX_OFFICIAL_PROVIDER_ID) {
            warnings
                .push("OpenAI Official 的模型已被全部过滤，本次聚合目录不包含官方模型".to_string());
        }
    }

    for loaded_provider in loaded {
        if let Some(warning) = loaded_provider.warning {
            warnings.push(warning);
        }
        let mut accepted = 0usize;
        let mut legacy_routes = Vec::new();
        for entry in loaded_provider.models {
            let Some((model, mut entry)) =
                normalize_catalog_entry(entry, loaded_provider.default_context_window)
            else {
                continue;
            };
            if is_model_excluded(&model_excludes, &loaded_provider.provider.id, &model) {
                continue;
            }
            inherit_official_tool_mode(&mut entry, &model, &official_tool_modes);
            // 改名后仍接受旧会话的请求 ID，别名只进入路由，不重复出现在菜单。
            if let Some(aliases) = entry.get("aliases").and_then(Value::as_array) {
                for alias in aliases.iter().filter_map(Value::as_str) {
                    let alias = alias.trim();
                    if !alias.is_empty() && alias != model {
                        let (slug, _) =
                            namespace_catalog_entry(&loaded_provider.provider, alias, json!({}));
                        legacy_routes
                            .push((slug, aggregate_route(&loaded_provider.provider.id, alias)));
                    }
                }
            }
            let (catalog_model, entry) =
                namespace_catalog_entry(&loaded_provider.provider, &model, entry);
            if let Some(existing) = routes.get(&catalog_model) {
                if existing.get("providerId").and_then(Value::as_str)
                    != Some(loaded_provider.provider.id.as_str())
                {
                    return Err(format!(
                        "Codex 聚合模型标识 {catalog_model} 对应多个供应商，请修改供应商名称后重试"
                    ));
                }
                continue;
            }
            routes.insert(
                catalog_model,
                aggregate_route(&loaded_provider.provider.id, model.as_str()),
            );
            merged_models.push(entry);
            accepted += 1;
        }
        if accepted > 0 {
            source_provider_ids.insert(loaded_provider.provider.id);
        }
        for (slug, route) in legacy_routes {
            if routes.get(&slug).is_some_and(|existing| existing != &route) {
                return Err(format!("Codex 历史模型标识 {slug} 与现有路由冲突"));
            }
            routes.insert(slug, route);
        }
    }

    if merged_models.is_empty() {
        let detail = if warnings.is_empty() {
            "所选供应商未配置 modelCatalog，且 /models 未返回模型".to_string()
        } else {
            warnings.join("；")
        };
        return Err(format!("所选供应商没有可聚合的 Codex 模型：{detail}"));
    }

    let mut settings_config = official.settings_config.clone();
    let root = settings_config
        .as_object_mut()
        .ok_or_else(|| "OpenAI Official 配置格式错误".to_string())?;
    root.insert(
        "modelCatalog".to_string(),
        json!({ "models": merged_models }),
    );
    root.insert("codexAggregateRoutes".to_string(), Value::Object(routes));

    let mut provider = Provider::with_id(
        CODEX_AGGREGATE_PROVIDER_ID.to_string(),
        "Codex Multi Provider".to_string(),
        settings_config,
        None,
    );
    provider.category = Some("router".to_string());
    provider.created_at = Some(chrono::Utc::now().timestamp_millis());
    provider.notes =
        Some("由 CC Switch 自动维护：Codex 下拉列表同时展示官方与第三方模型。".to_string());
    provider.icon = Some("openai".to_string());
    provider.icon_color = Some("#10A37F".to_string());
    provider.meta = Some(ProviderMeta {
        provider_type: Some("codex_aggregate".to_string()),
        ..Default::default()
    });

    Ok(CodexAggregationBuild {
        model_count: provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0),
        source_provider_count: source_provider_ids.len(),
        selected_provider_ids: selected_provider_ids_in_order,
        source_providers: source_provider_statuses,
        provider,
        warnings,
        official_catalog_hash,
    })
}

struct LoadedProviderModels {
    provider: Provider,
    models: Vec<Value>,
    default_context_window: Option<u64>,
    warning: Option<String>,
}

async fn load_provider_models(provider: Provider) -> LoadedProviderModels {
    let default_context_window = provider_default_context_window(&provider);
    let stored_models = provider
        .settings_config
        .pointer("/modelCatalog/models")
        .and_then(Value::as_array)
        .filter(|models| !models.is_empty())
        .cloned();

    if let Some(models) = stored_models {
        return LoadedProviderModels {
            provider,
            models,
            default_context_window,
            warning: None,
        };
    }

    let (base_url, api_key) = provider.resolve_usage_credentials(&AppType::Codex);
    if base_url.trim().is_empty() || api_key.trim().is_empty() {
        return LoadedProviderModels {
            warning: Some(format!(
                "{} 缺少可读取 /models 的 Base URL 或 API Key",
                provider.name
            )),
            provider,
            models: Vec::new(),
            default_context_window,
        };
    }

    let is_full_url = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.is_full_url)
        .unwrap_or(false);
    let user_agent = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.custom_user_agent_header().ok().flatten());
    let api_format = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref());
    let request_headers = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.local_proxy_request_overrides.as_ref())
        .map(|overrides| {
            overrides
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<BTreeMap<_, _>>()
        });
    match crate::services::model_fetch::fetch_models(
        &base_url,
        &api_key,
        is_full_url,
        None,
        user_agent,
        api_format,
        request_headers.as_ref(),
    )
    .await
    {
        Ok(models) => LoadedProviderModels {
            provider,
            models: models
                .into_iter()
                .map(|model| {
                    json!({
                        "model": model.id,
                        "displayName": model.id,
                    })
                })
                .collect(),
            default_context_window,
            warning: None,
        },
        Err(error) => LoadedProviderModels {
            warning: Some(format!("{} 获取 /models 失败: {error}", provider.name)),
            provider,
            models: Vec::new(),
            default_context_window,
        },
    }
}

/// 与上游 #8014 一致，综合 PATH 与近期线程；原生缓存仅补充客户端版本线索。
/// 不读取其模型内容：原生缓存没有账号归属，不能作为当前账号的目录。
fn resolve_official_catalog_version() -> Result<String, String> {
    let config_dir = crate::codex_config::get_codex_config_dir();
    let config_text = fs::read_to_string(config_dir.join("config.toml")).unwrap_or_default();
    let mut versions = crate::commands::get_local_codex_version()
        .ok()
        .into_iter()
        .collect::<Vec<_>>();
    for path in crate::codex_state_db::codex_state_db_paths(&config_dir, &config_text) {
        versions.extend(recent_thread_versions(&path));
    }
    if let Some(version) = fs::read(config_dir.join("models_cache.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("client_version")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
    {
        versions.push(version);
    }
    newest_codex_version(versions).ok_or_else(|| "未找到本机可用的 Codex 客户端版本".to_string())
}

fn newest_codex_version(versions: impl IntoIterator<Item = String>) -> Option<String> {
    versions
        .into_iter()
        .map(|version| version.trim().to_string())
        .filter(|version| {
            crate::commands::compare_semver(version, "0.0.0")
                .is_some_and(|order| order == std::cmp::Ordering::Greater)
        })
        .max_by(|a, b| crate::commands::compare_semver(a, b).unwrap_or(std::cmp::Ordering::Equal))
}

fn recent_thread_versions(path: &std::path::Path) -> Vec<String> {
    let read = || -> rusqlite::Result<Vec<String>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        let mut stmt = conn.prepare(
            "SELECT cli_version FROM threads WHERE cli_version <> '' ORDER BY created_at DESC LIMIT 20",
        )?;
        let versions = stmt.query_map([], |row| row.get(0))?.collect();
        versions
    };
    read().unwrap_or_default()
}

fn catalog_snapshot_hash(cache: &CodexOfficialModelsCache) -> String {
    // 客户端版本、fetched_at / etag 更新不等于模型目录变化。
    let data = serde_json::to_vec(&(&cache.account_identity, &cache.models))
        .expect("official catalog JSON is serializable");
    format!("{:x}", Sha256::digest(data))
}

fn catalog_needs_publication(db: &Database, cache: &CodexOfficialModelsCache) -> bool {
    db.get_setting(CODEX_AGGREGATE_MODELS_CACHE_HASH_SETTING)
        .ok()
        .flatten()
        .as_deref()
        != Some(catalog_snapshot_hash(cache).as_str())
}

async fn publish_official_catalog_if_changed(
    proxy_service: &crate::services::ProxyService,
    db: &Database,
) -> Result<Option<CodexAggregationStatus>, String> {
    let status = proxy_service.get_codex_aggregation_status().await?;
    if !should_refresh_official_catalog(&status) {
        return Ok(None);
    }
    let cache = load_official_catalog(db).await?;
    if !catalog_needs_publication(db, &cache) {
        return Ok(None);
    }
    proxy_service.refresh_codex_aggregation_if_enabled().await
}

/// 启动及手动刷新均检查相同发布基线；失败不推进基线，下次可重试。
pub async fn refresh_if_models_cache_changed(
    proxy_service: &crate::services::ProxyService,
    db: &Database,
) {
    if let Err(error) = publish_official_catalog_if_changed(proxy_service, db).await {
        let count = read_official_catalog_refresh(db)
            .map(|info| info.model_count)
            .unwrap_or(0);
        record_official_catalog_refresh(db, "failed", Some(error.clone()), count);
        log::warn!("启动时自动刷新 Codex 聚合目录失败: {error}");
    }
}

fn provider_default_context_window(provider: &Provider) -> Option<u64> {
    provider
        .settings_config
        .get("config")
        .and_then(Value::as_str)
        .and_then(|config| config.parse::<toml::Value>().ok())
        .and_then(|config| {
            config
                .get("model_context_window")
                .and_then(toml::Value::as_integer)
        })
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
}

async fn load_official_catalog(db: &Database) -> Result<CodexOfficialModelsCache, String> {
    let official = db
        .get_provider_by_id(CODEX_OFFICIAL_PROVIDER_ID, AppType::Codex.as_str())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "缺少 OpenAI Official 供应商".to_string())?;
    tokio::task::spawn_blocking(move || {
        let identity = if let Some(account_id) = official.meta.as_ref()
            .and_then(|meta| meta.managed_account_id_for("codex_oauth")) {
            let (workspace, user) = crate::proxy::providers::codex_oauth_auth::CodexOAuthManager::stored_catalog_identity(&account_id)
                .ok_or_else(|| "Codex OAuth 缺少可识别的账号身份".to_string())?;
            catalog_account_identity(&workspace, &user)
        } else {
            read_native_official_catalog_credentials()?.account_identity
        };
        read_official_catalog_cache(&identity)
    }).await.map_err(|error| format!("读取官方目录任务失败: {error}"))?
}

fn read_official_catalog_cache(identity: &str) -> Result<CodexOfficialModelsCache, String> {
    let path = codex_official_models_cache_path();
    let raw =
        fs::read(&path).map_err(|error| format!("请刷新官方模型目录：读取缓存失败: {error}"))?;
    let cache: CodexOfficialModelsCache = serde_json::from_slice(&raw)
        .map_err(|error| format!("请刷新官方模型目录：解析缓存失败: {error}"))?;
    // 客户端升级不会使同账号的已有目录失效；版本只用于在线请求和记录。
    if cache.account_identity != identity {
        return Err("官方模型缓存与当前账号不匹配，请刷新官方模型目录".to_string());
    }
    Ok(cache)
}

fn visible_official_models(entries: &[Value]) -> Vec<Value> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let Some(id) = catalog_model_id(entry) else {
            continue;
        };
        if !is_official_codex_model_id(&id)
            || model_entry_is_explicitly_unavailable(entry)
            || !seen.insert(id.clone())
        {
            continue;
        }
        let display_name = entry
            .get("display_name")
            .or_else(|| entry.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&id);
        let mut official = Map::new();
        official.insert("model".to_string(), json!(id));
        official.insert("displayName".to_string(), json!(display_name));
        official.insert(
            CODEX_OFFICIAL_CATALOG_ENTRY_FIELD.to_string(),
            entry.clone(),
        );
        models.push(Value::Object(official));
    }
    models
}

fn normalize_catalog_entry(
    entry: Value,
    default_context_window: Option<u64>,
) -> Option<(String, Value)> {
    let model = catalog_model_id(&entry)?;
    let mut object = entry.as_object().cloned().unwrap_or_default();
    object.insert("model".to_string(), json!(model));
    if object
        .get("displayName")
        .or_else(|| object.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        object.insert("displayName".to_string(), json!(model));
    }
    if object
        .get("contextWindow")
        .or_else(|| object.get("context_window"))
        .is_none()
    {
        if let Some(context_window) = default_context_window {
            object.insert("contextWindow".to_string(), json!(context_window));
        }
    }
    Some((model, Value::Object(object)))
}

fn namespace_catalog_entry(
    provider: &Provider,
    upstream_model: &str,
    entry: Value,
) -> (String, Value) {
    let mut object = entry.as_object().cloned().unwrap_or_default();
    let model_name = object
        .get("displayName")
        .or_else(|| object.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(upstream_model)
        .to_string();
    let provider_name = provider.name.trim();
    let provider_name = if provider_name.is_empty() {
        provider.id.as_str()
    } else {
        provider_name
    }
    .to_string();
    let catalog_model = if provider.id == CODEX_OFFICIAL_PROVIDER_ID {
        upstream_model.to_string()
    } else {
        format!("{upstream_model}/{provider_name}")
    };

    object.insert("model".to_string(), json!(catalog_model));
    let display_name = if provider.id == CODEX_OFFICIAL_PROVIDER_ID {
        model_name
    } else {
        format!("{model_name} / {provider_name}")
    };
    object.insert("displayName".to_string(), json!(display_name));
    (catalog_model, Value::Object(object))
}

/// GPT aliases routed through a third-party provider keep the official model's
/// tool mode. The route itself still points at the third-party provider.
fn inherit_official_tool_mode(
    entry: &mut Value,
    upstream_model: &str,
    official_tool_modes: &HashMap<String, String>,
) {
    if entry.get("toolMode").is_some() || entry.get("tool_mode").is_some() {
        return;
    }
    if let Some(tool_mode) = official_tool_modes.get(upstream_model) {
        entry["toolMode"] = json!(tool_mode);
    }
}

fn aggregate_route(provider_id: &str, upstream_model: &str) -> Value {
    json!({
        "providerId": provider_id,
        "model": upstream_model,
    })
}

fn catalog_model_id(entry: &Value) -> Option<String> {
    if let Some(model) = entry
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return Some(model.to_string());
    }
    ["model", "slug", "id", "name"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

fn is_official_codex_model_id(model_id: &str) -> bool {
    let id = model_id.trim().to_ascii_lowercase();
    // 带 `/` 的是聚合目录的命名空间键（如 `gpt-5.6-luna/token-free`），可能经由
    // models_cache.json 回流，不能被当成官方模型重新路由到 codex-official。
    if id.contains('/') {
        return false;
    }
    if id.starts_with("gpt-") || id.starts_with("codex-") || id.starts_with("chatgpt-") {
        return true;
    }
    ["o1", "o3", "o4", "o5"].iter().any(|prefix| {
        id == *prefix
            || id
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('-'))
    })
}

fn model_entry_is_explicitly_unavailable(entry: &Value) -> bool {
    [
        "supported_in_api",
        "supportedInApi",
        "available",
        "is_available",
        "isAvailable",
        "enabled",
    ]
    .iter()
    .any(|key| entry.get(*key).and_then(Value::as_bool) == Some(false))
        || entry.get("disabled").and_then(Value::as_bool) == Some(true)
        || entry
            .get("visibility")
            .or_else(|| entry.get("status"))
            .or_else(|| entry.get("availability"))
            .and_then(Value::as_str)
            .map(|value| value.to_ascii_lowercase())
            .is_some_and(|value| {
                matches!(
                    value.as_str(),
                    "hide" | "hidden" | "disabled" | "unavailable" | "unsupported" | "denied"
                )
            })
}

const ROUTE_HISTORY_SETTING: &str = "codex_aggregate_route_history";

fn append_route_models(map: &mut HashMap<String, String>, provider: &Provider) {
    let Some(routes) = provider
        .settings_config
        .get("codexAggregateRoutes")
        .and_then(Value::as_object)
    else {
        return;
    };
    for (slug, route) in routes {
        // 官方模型没有供应商后缀，不需要额外保存。
        if !slug.contains('/') {
            continue;
        }
        if let Some(model) = route
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            map.insert(slug.to_ascii_lowercase(), model.to_owned());
        }
    }
}

fn route_history(db: &Database) -> Result<HashMap<String, String>, String> {
    db.get_setting(ROUTE_HISTORY_SETTING)
        .map_err(|e| e.to_string())?
        .map(|raw| {
            serde_json::from_str(&raw).map_err(|e| format!("读取 Codex 历史模型别名失败: {e}"))
        })
        .unwrap_or_else(|| Ok(HashMap::new()))
}

/// 替换或移除旧目录前只保留别名和模型，不复制供应商配置及凭据。
pub(crate) fn remember_route_models(db: &Database, provider: &Provider) -> Result<(), String> {
    let mut history = route_history(db)?;
    append_route_models(&mut history, provider);
    db.set_setting(
        ROUTE_HISTORY_SETTING,
        &serde_json::to_string(&history).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("保存 Codex 历史模型别名失败: {e}"))
}

/// 用量回填优先使用当前目录，已下架的模型再查历史发布记录。
pub fn aggregate_route_model_map(db: &Database) -> HashMap<String, String> {
    let mut map = route_history(db).unwrap_or_else(|error| {
        log::warn!("{error}");
        HashMap::new()
    });
    if let Ok(Some(provider)) =
        db.get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, AppType::Codex.as_str())
    {
        append_route_models(&mut map, &provider);
    }
    map
}

pub fn aggregate_provider_stats(provider: &Provider) -> (usize, usize) {
    let model_count = provider
        .settings_config
        .pointer("/modelCatalog/models")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let source_provider_count = provider
        .settings_config
        .get("codexAggregateRoutes")
        .and_then(Value::as_object)
        .map(|routes| {
            routes
                .values()
                .filter_map(|route| {
                    route.as_str().or_else(|| {
                        route
                            .get("providerId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|provider_id| !provider_id.is_empty())
                    })
                })
                .collect::<HashSet<_>>()
                .len()
        })
        .unwrap_or(0);
    (model_count, source_provider_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_card(id: &str, name: &str, model: &str) -> Provider {
        Provider::with_id(
            id.into(),
            name.into(),
            json!({
                "auth": {"OPENAI_API_KEY":"test-key"},
                "config": "",
                "modelCatalog":{"models":[{"model":model}]}
            }),
            None,
        )
    }

    fn aggregation_state(selected: &str) -> crate::AppState {
        let db = std::sync::Arc::new(Database::memory().unwrap());
        db.init_default_official_providers().unwrap();
        for (id, name, model) in [
            ("first", "Relay", "kimi-k3"),
            ("second", "Other", "qwen3.8-max"),
        ] {
            db.save_provider("codex", &source_card(id, name, model))
                .unwrap();
        }
        db.set_setting(CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING, selected)
            .unwrap();
        crate::AppState::new(db)
    }

    fn activate_aggregation(state: &crate::AppState) {
        let db = &state.db;
        db.set_current_provider("codex", "second").unwrap();
        crate::settings::set_current_provider(&AppType::Codex, Some("second")).unwrap();
        tauri::async_runtime::block_on(async {
            let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
            config.enabled = true;
            db.update_proxy_config_for_app(config).await.unwrap();
            let previous = db.get_provider_by_id("second", "codex").unwrap().unwrap();
            state
                .proxy_service
                .update_live_backup_from_provider("codex", &previous)
                .await
                .unwrap();
            assert!(
                state
                    .proxy_service
                    .set_codex_aggregation(true)
                    .await
                    .unwrap()
                    .enabled
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn deleting_an_inactive_selection_never_opts_in_other_sources() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first"]"#);
        crate::ProviderService::delete(&state, AppType::Codex, "first").unwrap();
        for setting in [r#"["first"]"#, "[]", ""] {
            state
                .db
                .set_setting(CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING, setting)
                .unwrap();
            let sources = codex_aggregation_source_providers(&state.db).unwrap();
            assert!(!sources.is_empty());
            assert!(sources.iter().all(|p| p.selected == setting.is_empty()));
        }
    }

    #[test]
    #[serial_test::serial]
    fn deleting_the_last_or_only_usable_source_keeps_the_published_route() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first"]"#);
        activate_aggregation(&state);
        let db = &state.db;
        for selection in [r#"["first"]"#, r#"["first","codex-official"]"#] {
            db.set_setting(CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING, selection)
                .unwrap();
            let error =
                crate::ProviderService::delete(&state, AppType::Codex, "first").unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(if selection.contains("official") {
                        "官方源为空"
                    } else {
                        "至少需要一个来源"
                    }),
                "{error}"
            );
            assert!(db.get_provider_by_id("first", "codex").unwrap().is_some());
            let agg = db
                .get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
                .unwrap()
                .unwrap();
            assert_eq!(
                agg.settings_config["codexAggregateRoutes"]["kimi-k3/Relay"]["providerId"],
                "first"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn source_removal_republishes_remaining_routes_and_retains_usage_aliases_on_exit() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first","second"]"#);
        activate_aggregation(&state);
        let db = &state.db;
        crate::ProviderService::delete(&state, AppType::Codex, "first").unwrap();
        assert!(db.get_provider_by_id("first", "codex").unwrap().is_none());
        let agg = db
            .get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
            .unwrap()
            .unwrap();
        assert_eq!(
            agg.settings_config["codexAggregateRoutes"],
            json!({"qwen3.8-max/Other":{"providerId":"second","model":"qwen3.8-max"}})
        );
        assert_eq!(aggregate_route_model_map(db)["kimi-k3/relay"], "kimi-k3");
        let status =
            tauri::async_runtime::block_on(state.proxy_service.set_codex_aggregation(false))
                .unwrap();
        assert!(!status.enabled);
        assert_eq!(
            db.get_current_provider("codex").unwrap().as_deref(),
            Some("second")
        );
        assert!(db
            .get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
            .unwrap()
            .is_none());
        let aliases = aggregate_route_model_map(db);
        assert_eq!(aliases["kimi-k3/relay"], "kimi-k3");
        assert_eq!(aliases["qwen3.8-max/other"], "qwen3.8-max");
    }

    #[test]
    #[serial_test::serial]
    fn aggregation_blocks_manual_stop_and_switch_until_normal_exit() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first"]"#);
        activate_aggregation(&state);
        let proxy = &state.proxy_service;
        assert!(crate::ProviderService::switch(&state, AppType::Codex, "second").is_err());
        use crate::services::profile::{ProfileScope, ProfileService};
        let profile = ProfileService::create(&state, "codex-test", ProfileScope::Codex).unwrap();
        assert!(
            ProfileService::apply(&state, &profile.id, ProfileScope::Codex)
                .unwrap_err()
                .to_string()
                .contains("关闭 Codex 多模型聚合")
        );
        let agg = state
            .db
            .get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
            .unwrap()
            .unwrap();
        assert!(!crate::proxy::provider_router::provider_supports_failover(
            "codex", &agg
        ));
        tauri::async_runtime::block_on(async {
            assert!(proxy.set_takeover_for_app("codex", false).await.is_err());
            assert!(proxy.stop_with_restore().await.is_err());
            assert!(proxy.switch_proxy_target("codex", "second").await.is_err());
            assert!(proxy.get_codex_aggregation_status().await.unwrap().enabled);
            assert!(state.db.get_live_backup("codex").await.unwrap().is_some());
            assert_eq!(
                crate::settings::get_current_provider(&AppType::Codex).as_deref(),
                Some(CODEX_AGGREGATE_PROVIDER_ID)
            );
            assert!(!proxy.set_codex_aggregation(false).await.unwrap().enabled);
            proxy.set_takeover_for_app("codex", false).await.unwrap();
            assert!(
                !state
                    .db
                    .get_proxy_config_for_app("codex")
                    .await
                    .unwrap()
                    .enabled
            );
            assert!(state.db.get_live_backup("codex").await.unwrap().is_none());
        });
    }

    #[test]
    #[serial_test::serial]
    fn failover_blocks_aggregation_and_conflicting_routes_never_replace_the_catalog() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first","second"]"#);
        let db = &state.db;
        db.set_proxy_flags_sync("codex", true, true).unwrap();
        assert!(
            tauri::async_runtime::block_on(state.proxy_service.set_codex_aggregation(true))
                .unwrap_err()
                .contains("故障转移")
        );
        db.set_proxy_flags_sync("codex", true, false).unwrap();
        activate_aggregation(&state);
        let original = db
            .get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
            .unwrap()
            .unwrap();
        for (a, b) in [(1, 2), (2, 1)] {
            for (id, sort) in [("first", a), ("second", b)] {
                let mut card = source_card(id, "Relay", "kimi-k3");
                card.sort_index = Some(sort);
                db.save_provider("codex", &card).unwrap();
            }
            let err = tauri::async_runtime::block_on(
                state.proxy_service.refresh_codex_aggregation_if_enabled(),
            )
            .unwrap_err();
            assert!(
                err.contains("kimi-k3/Relay") && err.contains("修改供应商名称"),
                "{err}"
            );
            assert_eq!(
                db.get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
                    .unwrap()
                    .unwrap()
                    .settings_config,
                original.settings_config
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn universal_delete_and_disable_preserve_the_last_codex_source() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["universal-codex-shared"]"#);
        let mut parent = crate::provider::UniversalProvider::new(
            "shared".into(),
            "Shared".into(),
            "custom".into(),
            "https://relay.example".into(),
            "test-key".into(),
        );
        parent.apps.codex = true;
        state.db.save_universal_provider(&parent).unwrap();
        let child = source_card("universal-codex-shared", "Shared", "kimi-k3");
        state.db.save_provider("codex", &child).unwrap();
        activate_aggregation(&state);
        assert!(crate::ProviderService::delete_universal(&state, "shared")
            .unwrap_err()
            .to_string()
            .contains("至少需要一个来源"));
        assert!(state.db.get_universal_provider("shared").unwrap().is_some());
        parent.apps.codex = false;
        state.db.save_universal_provider(&parent).unwrap();
        assert!(
            crate::ProviderService::sync_universal_to_apps(&state, "shared")
                .unwrap_err()
                .to_string()
                .contains("至少需要一个来源")
        );
        assert!(state
            .db
            .get_provider_by_id(&child.id, "codex")
            .unwrap()
            .is_some());
    }

    #[test]
    #[serial_test::serial]
    fn exit_preserves_aggregation_and_old_stopped_state_can_still_restore() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first"]"#);
        activate_aggregation(&state);
        let proxy = &state.proxy_service;
        tauri::async_runtime::block_on(async {
            proxy.stop_with_restore_keep_state().await.unwrap();
            assert!(proxy.get_codex_aggregation_status().await.unwrap().enabled);
            // 旧版本停止代理后仍可能选中聚合卡。
            state
                .db
                .set_proxy_flags_sync("codex", false, false)
                .unwrap();
            assert!(!proxy.set_codex_aggregation(false).await.unwrap().enabled);
            assert_eq!(
                crate::settings::get_current_provider(&AppType::Codex).as_deref(),
                Some("second")
            );
            assert_eq!(
                state.db.get_current_provider("codex").unwrap().as_deref(),
                Some("second")
            );
            assert!(state
                .db
                .get_provider_by_id(CODEX_AGGREGATE_PROVIDER_ID, "codex")
                .unwrap()
                .is_none());
            proxy.stop_with_restore().await.unwrap();
        });
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn aggregation_restores_live_after_restart_and_manual_stops_leave_it_running() {
        let _home = crate::test_support::TestHome::new();
        let state = aggregation_state(r#"["first"]"#);
        let db = &state.db;
        let mut config = db.get_proxy_config().await.unwrap();
        config.listen_port = 0;
        db.update_proxy_config(config).await.unwrap();
        crate::codex_config::write_codex_live_atomic(&json!({}), Some("model = \"gpt-5.4\"\n"))
            .unwrap();
        db.set_current_provider("codex", CODEX_OFFICIAL_PROVIDER_ID)
            .unwrap();
        crate::settings::set_current_provider(&AppType::Codex, Some(CODEX_OFFICIAL_PROVIDER_ID))
            .unwrap();
        let proxy = &state.proxy_service;
        assert!(proxy.set_codex_aggregation(true).await.unwrap().enabled);
        let live =
            || std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
        let aggregate_live = live();
        assert!(proxy.detect_takeover_in_live_config_for_app(&AppType::Codex));
        assert!(proxy.stop_with_restore().await.is_err());
        assert!(proxy.set_takeover_for_app("codex", false).await.is_err());
        assert!(proxy.is_running().await);
        assert_eq!(live(), aggregate_live);
        proxy.stop_with_restore_keep_state().await.unwrap();
        assert!(!proxy.is_running().await);

        let restarted = crate::ProxyService::new(db.clone());
        restarted
            .restore_takeover_on_startup("codex")
            .await
            .unwrap();
        assert!(restarted.is_running().await);
        assert!(restarted.detect_takeover_in_live_config_for_app(&AppType::Codex));
        let router = crate::proxy::ProviderRouter::new(db.clone());
        let (routes, applied) = router
            .select_providers_for_request("codex", &json!({"model":"kimi-k3/Relay"}))
            .await
            .unwrap();
        assert!(applied);
        assert_eq!(routes[0].id, "first");
        assert!(
            !restarted
                .set_codex_aggregation(false)
                .await
                .unwrap()
                .enabled
        );
        assert!(!restarted.is_running().await);
        assert!(!restarted.detect_takeover_in_live_config_for_app(&AppType::Codex));
        assert_eq!(
            db.get_current_provider("codex").unwrap().as_deref(),
            Some(CODEX_OFFICIAL_PROVIDER_ID)
        );
    }

    struct CatalogTestHome {
        _dir: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
    }

    impl CatalogTestHome {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os("CC_SWITCH_TEST_HOME");
            std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
            crate::settings::reload_settings().unwrap();
            Self {
                _dir: dir,
                previous,
            }
        }
    }

    impl Drop for CatalogTestHome {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
                None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
            }
            let _ = crate::settings::reload_settings();
        }
    }

    const TEST_CATALOG_VERSION: &str = "999.0.0";

    fn seed_official_catalog(models: Vec<Value>) {
        let codex_dir = crate::codex_config::get_codex_config_dir();
        crate::config::write_json_file(
            &codex_dir.join("auth.json"),
            &json!({
                "tokens": {
                    "account_id": "test-workspace", "access_token": "fixture-access",
                    "id_token": crate::codex_config::test_codex_id_token("test-user")
                }
            }),
        )
        .unwrap();
        // 原生目录仅作为版本线索，内容不可混入官方快照。
        crate::config::write_json_file(
            &codex_dir.join("models_cache.json"),
            &json!({
                "client_version": TEST_CATALOG_VERSION,
                "models": [{"slug": "gpt-native-cache-must-not-leak"}]
            }),
        )
        .unwrap();
        save_official_catalog_cache(
            TEST_CATALOG_VERSION.to_string(),
            catalog_account_identity("test-workspace", "sub:test-user"),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog { models, etag: None },
        )
        .unwrap();
    }

    #[test]
    fn official_catalog_version_uses_newest_local_client_in_either_direction() {
        for versions in [
            ["0.152.1", "0.155.0-alpha.16.3", "0.164.0"],
            ["0.164.0", "0.155.0-alpha.16.3", "0.152.1"],
            ["0.164.0-alpha.10", "0.164.0-alpha.2", "0.164.0"],
        ] {
            assert_eq!(
                newest_codex_version(versions.map(str::to_string)).as_deref(),
                Some("0.164.0")
            );
        }
        assert_eq!(
            newest_codex_version(["invalid", "0.0.0"].map(str::to_string)),
            None
        );
    }

    #[test]
    fn official_catalog_reads_recent_versions_from_real_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state_5.sqlite");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (cli_version TEXT, created_at INTEGER);
            INSERT INTO threads VALUES ('0.152.1', 1), ('0.164.0', 2);",
        )
        .unwrap();
        assert_eq!(recent_thread_versions(&path), ["0.164.0", "0.152.1"]);
        assert!(recent_thread_versions(&dir.path().join("absent.sqlite")).is_empty());
        assert!(!dir.path().join("absent.sqlite").exists());
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_native_metadata_is_only_a_version_hint() {
        let _home = CatalogTestHome::new();
        seed_official_catalog(vec![json!({"slug": "gpt-6.1-sol"})]);
        assert_eq!(
            resolve_official_catalog_version().unwrap(),
            TEST_CATALOG_VERSION
        );
        let identity = catalog_account_identity("test-workspace", "sub:test-user");
        let cache = read_official_catalog_cache(&identity).unwrap();
        assert_eq!(
            visible_official_models(&cache.models)[0]["model"],
            "gpt-6.1-sol"
        );
        fs::remove_file(codex_official_models_cache_path()).unwrap();
        // 没有 X 成功快照时不能退回账号归属未知的原生模型列表。
        assert!(read_official_catalog_cache(&identity).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_offline_reuse_requires_same_account() {
        let _home = CatalogTestHome::new();
        seed_official_catalog(vec![json!({"slug": "gpt-6.1-sol"})]);
        let identity = catalog_account_identity("test-workspace", "sub:test-user");
        assert!(read_official_catalog_cache(&identity).is_ok());
        let other_user = catalog_account_identity("test-workspace", "sub:another-user");
        assert!(read_official_catalog_cache(&other_user).is_err());
        let other_workspace = catalog_account_identity("another-workspace", "sub:test-user");
        assert!(read_official_catalog_cache(&other_workspace).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_version_only_refresh_does_not_require_publication() {
        let _home = CatalogTestHome::new();
        let models = vec![json!({"slug": "gpt-6.1-sol"})];
        seed_official_catalog(models.clone());
        let identity = catalog_account_identity("test-workspace", "sub:test-user");
        let before = read_official_catalog_cache(&identity).unwrap();
        let db = Database::memory().unwrap();
        record_models_cache_hash(&db, Some(&catalog_snapshot_hash(&before)));

        assert!(!save_official_catalog_cache(
            "1000.0.0".to_string(),
            identity.clone(),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog {
                models,
                etag: Some("new-etag".to_string()),
            },
        )
        .unwrap());

        let after = read_official_catalog_cache(&identity).unwrap();
        assert_eq!(after.client_version, "1000.0.0");
        assert_eq!(after.etag.as_deref(), Some("new-etag"));
        assert!(!catalog_needs_publication(&db, &after));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn official_catalog_retries_failed_publication_even_when_fetch_is_unchanged() {
        let _home = CatalogTestHome::new();
        let models = vec![json!({"slug": "gpt-6.1-sol"})];
        seed_official_catalog(models.clone());
        let db = Database::memory().unwrap();
        let cache = read_official_catalog_cache(&catalog_account_identity(
            "test-workspace",
            "sub:test-user",
        ))
        .unwrap();
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({"auth": {}, "config": ""}),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .unwrap();
        db.set_setting(
            CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING,
            r#"["codex-official"]"#,
        )
        .unwrap();
        // 真实写入失败：让 X 生成的目录目标暂时成为目录（不是文件）。
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        fs::create_dir_all(&catalog_path).unwrap();
        let build = build_codex_aggregate_provider(&db).await.unwrap();
        assert!(
            crate::codex_config::prepare_codex_config_text_with_model_catalog(
                &build.provider.settings_config,
                "",
                crate::codex_config::CodexCatalogToolProfile::NativeResponses,
            )
            .is_err()
        );
        assert!(catalog_needs_publication(&db, &cache));
        let unchanged = save_official_catalog_cache(
            TEST_CATALOG_VERSION.to_string(),
            cache.account_identity.clone(),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog { models, etag: None },
        )
        .unwrap();
        assert!(!unchanged);
        assert!(catalog_needs_publication(&db, &cache));
        fs::remove_dir(&catalog_path).unwrap();
        let rebuilt = build_codex_aggregate_provider(&db).await.unwrap();
        crate::codex_config::prepare_codex_config_text_with_model_catalog(
            &rebuilt.provider.settings_config,
            "",
            crate::codex_config::CodexCatalogToolProfile::NativeResponses,
        )
        .unwrap();
        record_models_cache_hash(&db, rebuilt.official_catalog_hash.as_deref());
        assert!(!catalog_needs_publication(&db, &cache));
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_replaces_snapshot_when_official_removes_models() {
        let _home = CatalogTestHome::new();
        seed_official_catalog(vec![
            json!({"slug": "gpt-6.1-sol"}),
            json!({"slug": "gpt-6-sol"}),
            json!({"slug": "gpt-reserve", "visibility": "hide"}),
        ]);
        let identity = catalog_account_identity("test-workspace", "sub:test-user");
        let before = read_official_catalog_cache(&identity).unwrap();
        assert_eq!(visible_official_models(&before.models).len(), 2);
        assert!(save_official_catalog_cache(
            TEST_CATALOG_VERSION.to_string(),
            identity.clone(),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog {
                models: vec![json!({"slug": "gpt-6.1-sol"})],
                etag: None,
            }
        )
        .unwrap());
        let after = read_official_catalog_cache(&identity).unwrap();
        assert_eq!(visible_official_models(&after.models).len(), 1);
        assert_ne!(
            catalog_snapshot_hash(&before),
            catalog_snapshot_hash(&after)
        );
    }

    #[test]
    fn official_model_filter_rejects_third_party_catalog_entries() {
        assert!(is_official_codex_model_id("gpt-5.6-sol"));
        assert!(is_official_codex_model_id("o4-mini"));
        assert!(!is_official_codex_model_id("qwen3.8-max"));
        assert!(!is_official_codex_model_id("kimi-k2.7-code"));
    }

    #[test]
    fn official_model_filter_rejects_namespaced_catalog_entries() {
        assert!(!is_official_codex_model_id("gpt-5.6-luna/token-free"));
        assert!(!is_official_codex_model_id("gpt-5.6-sol/token-free"));
        assert!(!is_official_codex_model_id("gpt-5.5/Some Provider"));
    }

    #[test]
    fn catalog_normalization_keeps_model_and_adds_provider_context() {
        let (model, entry) = normalize_catalog_entry(
            json!({ "model": "qwen3.8-max", "displayName": "Qwen" }),
            Some(262_144),
        )
        .expect("catalog entry");
        assert_eq!(model, "qwen3.8-max");
        assert_eq!(entry["contextWindow"], json!(262_144));
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_read_preserves_complete_entry_from_cache() {
        let dir = tempfile::tempdir().expect("create isolated home");
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        let official_entry = json!({
            "slug": "gpt-5.6-sol",
            "display_name": "GPT-5.6-Sol",
            "supported_reasoning_levels": [
                { "effort": "low" },
                { "effort": "medium" },
                { "effort": "high" },
                { "effort": "xhigh" },
                { "effort": "max" },
                { "effort": "ultra" }
            ],
            "default_reasoning_level": "low",
            "base_instructions": "official sol instructions",
            "model_messages": {
                "instructions_template": "official sol template"
            },
            "comp_hash": "official-comp-hash",
            "service_tiers": [{ "id": "priority" }],
            "use_responses_lite": true
        });
        std::fs::write(
            codex_dir.join("models_cache.json"),
            serde_json::to_string(&json!({
                "models": [
                    official_entry.clone(),
                    {
                        "slug": "kimi-k3",
                        "display_name": "Kimi K3",
                        "supported_reasoning_levels": [{ "effort": "max" }]
                    }
                ]
            }))
            .expect("serialize models cache"),
        )
        .expect("write models cache");

        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        seed_official_catalog(vec![official_entry.clone(), json!({"slug": "kimi-k3"})]);
        let cache = read_official_catalog_cache(&catalog_account_identity(
            "test-workspace",
            "sub:test-user",
        ))
        .expect("read official models");
        let models = visible_official_models(&cache.models);

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();

        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], "gpt-5.6-sol");
        assert_eq!(models[0]["displayName"], "GPT-5.6-Sol");
        assert_eq!(
            models[0][CODEX_OFFICIAL_CATALOG_ENTRY_FIELD], official_entry,
            "official model descriptors must survive aggregation byte-for-byte"
        );
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_prefers_cc_switch_startup_cache() {
        let dir = tempfile::tempdir().expect("create isolated home");
        let codex_dir = dir.path().join(".codex");
        let app_dir = dir.path().join(".cc-switch-x");
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::create_dir_all(&app_dir).expect("create app dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.6-sol","display_name":"GPT-5.6 Sol"}]}"#,
        )
        .expect("write stale Codex cache");
        let refreshed_entry = json!({
            "slug": "gpt-6.1-sol",
            "display_name": "GPT-6.1 Sol",
            "supported_reasoning_levels": [{ "effort": "max" }]
        });
        std::fs::write(
            app_dir.join(CODEX_OFFICIAL_MODELS_CACHE_FILENAME),
            serde_json::to_string(&CodexOfficialModelsCache {
                fetched_at: "2026-10-07T00:00:00Z".to_string(),
                client_version: "0.160.1".to_string(),
                account_identity: "test-identity".to_string(),
                etag: Some("latest".to_string()),
                models: vec![refreshed_entry.clone()],
            })
            .expect("serialize CC Switch cache"),
        )
        .expect("write CC Switch cache");

        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        let cache = read_official_catalog_cache("test-identity").expect("read official snapshot");
        let models = visible_official_models(&cache.models);

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();

        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], "gpt-6.1-sol");
        assert_eq!(
            models[0][CODEX_OFFICIAL_CATALOG_ENTRY_FIELD],
            refreshed_entry
        );
    }

    #[test]
    fn startup_official_refresh_requires_enabled_aggregation_and_official_source() {
        let mut status = CodexAggregationStatus::disabled();
        assert!(!should_refresh_official_catalog(&status));

        status.enabled = true;
        assert!(!should_refresh_official_catalog(&status));

        status
            .selected_provider_ids
            .push(CODEX_OFFICIAL_PROVIDER_ID.to_string());
        assert!(should_refresh_official_catalog(&status));

        status.enabled = false;
        assert!(!should_refresh_official_catalog(&status));
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_save_never_writes_codex_private_cache() {
        let dir = tempfile::tempdir().expect("create isolated home");
        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        let models = vec![json!({
            "slug": "gpt-6.1-sol",
            "display_name": "GPT-6.1 Sol"
        })];
        let updated = save_official_catalog_cache(
            "0.160.1".to_string(),
            "test-identity".to_string(),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog {
                models: models.clone(),
                etag: Some("latest".to_string()),
            },
        )
        .expect("save CC Switch official cache");
        let unchanged = save_official_catalog_cache(
            "0.160.1".to_string(),
            "test-identity".to_string(),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog {
                models,
                etag: Some("new-etag-with-same-models".to_string()),
            },
        )
        .expect("keep identical cache");

        assert!(updated);
        assert!(!unchanged);
        assert!(dir
            .path()
            .join(".cc-switch-x")
            .join(CODEX_OFFICIAL_MODELS_CACHE_FILENAME)
            .exists());
        assert!(!dir.path().join(".codex/models_cache.json").exists());

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();
    }

    #[test]
    #[serial_test::serial]
    fn official_catalog_does_not_read_legacy_backup_file() {
        let dir = tempfile::tempdir().expect("create isolated home");
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.cc-switch-backup.json"),
            r#"{"models":[{"slug":"gpt-6-sol","display_name":"GPT-6-Sol"}]}"#,
        )
        .expect("write legacy backup");

        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        let result = read_official_catalog_cache("test-identity");

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();

        assert!(result.is_err());
    }

    #[test]
    fn default_source_selection_includes_all_real_providers() {
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        let third_party = Provider::with_id(
            "provider-a".to_string(),
            "Provider A".to_string(),
            json!({}),
            None,
        );
        let mut aggregate = Provider::with_id(
            CODEX_AGGREGATE_PROVIDER_ID.to_string(),
            "Codex Multi Provider".to_string(),
            json!({}),
            None,
        );
        aggregate.meta = Some(ProviderMeta {
            provider_type: Some("codex_aggregate".to_string()),
            ..Default::default()
        });

        let providers = real_codex_source_providers(vec![official, third_party, aggregate]);
        let selected = resolve_selected_provider_ids(&providers, None);

        assert_eq!(providers.len(), 2);
        assert!(selected.contains(CODEX_OFFICIAL_PROVIDER_ID));
        assert!(selected.contains("provider-a"));
    }

    #[test]
    fn conversion_source_providers_are_aggregatable_by_default() {
        let db = Database::memory().expect("in-memory database");
        let mut official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        let chat_provider = Provider::with_id(
            "provider-chat".to_string(),
            "Provider Chat".to_string(),
            json!({ "apiFormat": "openai_chat" }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");
        db.save_provider(AppType::Codex.as_str(), &chat_provider)
            .expect("save chat provider");

        let sources = codex_aggregation_source_providers(&db).expect("sources");
        let chat = sources
            .iter()
            .find(|source| source.provider_id == "provider-chat")
            .expect("chat source");
        assert!(chat.conversion_required);
        assert!(chat.selected);
        assert!(
            normalize_codex_aggregation_source_ids(&db, &[String::from("provider-chat")]).is_ok()
        );
    }

    #[tokio::test]
    async fn aggregate_build_uses_only_selected_source_providers() {
        let db = Database::memory().expect("in-memory database");
        let mut official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());
        let provider_a = Provider::with_id(
            "provider-a".to_string(),
            "Provider A".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "a" },
                "config": "",
                "modelCatalog": {
                    "models": [{ "model": "model-a", "displayName": "Model A", "aliases": ["old-model-a"] }]
                }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "provider-b".to_string(),
            "Provider B".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "b" },
                "config": "",
                "modelCatalog": {
                    "models": [{ "model": "model-b", "displayName": "Model B" }]
                }
            }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");
        db.save_provider(AppType::Codex.as_str(), &provider_a)
            .expect("save provider a");
        db.save_provider(AppType::Codex.as_str(), &provider_b)
            .expect("save provider b");
        db.set_setting(
            CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING,
            r#"["provider-a"]"#,
        )
        .expect("save source selection");

        let build = build_codex_aggregate_provider(&db)
            .await
            .expect("build aggregate");
        let models = build
            .provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .expect("model catalog");

        assert_eq!(build.selected_provider_ids, vec!["provider-a"]);
        assert_eq!(build.source_provider_count, 1);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], "model-a/Provider A");
        assert_eq!(
            build.provider.settings_config["codexAggregateRoutes"]["old-model-a/Provider A"]
                ["model"],
            "old-model-a"
        );
        assert!(!models
            .iter()
            .any(|entry| entry["model"] == "old-model-a/Provider A"));
        assert_eq!(
            build.provider.settings_config["codexAggregateRoutes"]["model-a/Provider A"]
                ["providerId"],
            "provider-a"
        );
        assert!(build.provider.settings_config["codexAggregateRoutes"]
            .get("model-b/Provider B")
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn aggregate_gpt_alias_keeps_official_tool_mode() {
        let _home = CatalogTestHome::new();
        seed_official_catalog(vec![json!({
            "slug": "gpt-5.6-sol",
            "display_name": "GPT-5.6-Sol",
            "tool_mode": "code_mode_only",
            "shell_type": "shell_command",
            "base_instructions": "official instructions",
            "supported_reasoning_levels": [{ "effort": "low" }]
        })]);

        let db = Database::memory().expect("in-memory database");
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        let token_free = Provider::with_id(
            "token-free".to_string(),
            "token-free".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "fixture" },
                "config": "",
                "modelCatalog": {
                    "models": [{ "model": "gpt-5.6-sol", "displayName": "gpt-5.6-sol" }]
                }
            }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");
        db.save_provider(AppType::Codex.as_str(), &token_free)
            .expect("save token-free");

        let build = build_codex_aggregate_provider(&db)
            .await
            .expect("build aggregate");
        let models = build
            .provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .expect("model catalog");
        let alias = models
            .iter()
            .find(|model| model["model"] == "gpt-5.6-sol/token-free")
            .expect("token-free alias");
        assert_eq!(alias["toolMode"], "code_mode_only");
        assert_eq!(
            build.provider.settings_config["codexAggregateRoutes"]["gpt-5.6-sol/token-free"]
                ["providerId"],
            "token-free"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn aggregate_build_reuses_official_cache_after_client_upgrade() {
        let _home = CatalogTestHome::new();
        let official_models = vec![json!({"slug": "gpt-6.1-sol"})];
        seed_official_catalog(official_models.clone());
        let identity = catalog_account_identity("test-workspace", "sub:test-user");
        save_official_catalog_cache(
            "0.152.1".to_string(),
            identity.clone(),
            crate::services::codex_oauth_models::CodexOAuthModelCatalog {
                models: official_models,
                etag: None,
            },
        )
        .unwrap();
        assert_eq!(
            resolve_official_catalog_version().unwrap(),
            TEST_CATALOG_VERSION
        );

        let db = Database::memory().unwrap();
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({"auth": {}, "config": ""}),
            None,
        );
        let mut third_party = Provider::with_id(
            "dashscope-chat".to_string(),
            "dashscope-chat".to_string(),
            json!({
                "auth": {},
                "config": "",
                "modelCatalog": {"models": [{"model": "kimi-k3"}]}
            }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .unwrap();
        db.save_provider(AppType::Codex.as_str(), &third_party)
            .unwrap();
        let before = build_codex_aggregate_provider(&db).await.unwrap();
        assert_eq!(before.model_count, 2);

        third_party.settings_config["modelCatalog"]["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"model": "kimi-k3.1-pro"}));
        db.save_provider(AppType::Codex.as_str(), &third_party)
            .unwrap();
        let after = build_codex_aggregate_provider(&db).await.unwrap();
        assert_eq!(after.model_count, 3);
        let routes = &after.provider.settings_config["codexAggregateRoutes"];
        assert_eq!(
            routes["gpt-6.1-sol"]["providerId"],
            CODEX_OFFICIAL_PROVIDER_ID
        );
        assert_eq!(
            routes["kimi-k3.1-pro/dashscope-chat"]["providerId"],
            "dashscope-chat"
        );
        assert_eq!(
            read_official_catalog_cache(&identity)
                .unwrap()
                .client_version,
            "0.152.1"
        );
        assert_eq!(before.official_catalog_hash, after.official_catalog_hash);
    }

    /// 官方源读空（如官方目录缓存被移走/写空）时必须拒绝重建，
    /// 防止残缺目录顶掉现有官方路由（2026-09-03 事故防护）。
    #[tokio::test]
    #[serial_test::serial]
    async fn aggregate_build_refuses_rebuild_when_official_source_is_empty() {
        let dir = tempfile::tempdir().expect("create isolated home without models_cache");
        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        let db = Database::memory().expect("in-memory database");
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");

        let result = build_codex_aggregate_provider(&db).await;

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();

        match result {
            Err(error) => assert!(
                error.contains("官方源为空"),
                "unexpected error message: {error}"
            ),
            Ok(_) => panic!("官方源为空时必须拒绝重建"),
        }
    }

    #[test]
    fn gpt_alias_inherits_official_tool_mode_but_keeps_explicit_override() {
        let mut official_tool_modes = HashMap::new();
        official_tool_modes.insert("gpt-5.6-sol".to_string(), "code_mode_only".to_string());

        let mut alias = json!({
            "model": "gpt-5.6-sol",
            "displayName": "GPT-5.6-Sol"
        });
        inherit_official_tool_mode(&mut alias, "gpt-5.6-sol", &official_tool_modes);
        assert_eq!(alias["toolMode"], "code_mode_only");

        let mut explicit = json!({
            "model": "gpt-5.6-sol",
            "toolMode": "code_mode"
        });
        inherit_official_tool_mode(&mut explicit, "gpt-5.6-sol", &official_tool_modes);
        assert_eq!(explicit["toolMode"], "code_mode");
    }

    #[test]
    fn catalog_namespace_keeps_same_model_from_different_providers() {
        let provider_a = Provider::with_id(
            "provider-a".to_string(),
            "Provider A".to_string(),
            json!({}),
            None,
        );
        let provider_b = Provider::with_id(
            "provider-b".to_string(),
            "Provider B".to_string(),
            json!({}),
            None,
        );

        let (model_a, entry_a) = namespace_catalog_entry(
            &provider_a,
            "gpt-5.6-sol",
            json!({ "displayName": "GPT-5.6-Sol" }),
        );
        let (model_b, entry_b) = namespace_catalog_entry(
            &provider_b,
            "gpt-5.6-sol",
            json!({ "displayName": "GPT-5.6-Sol" }),
        );

        assert_eq!(model_a, "gpt-5.6-sol/Provider A");
        assert_eq!(model_b, "gpt-5.6-sol/Provider B");
        assert_ne!(model_a, model_b);
        assert_eq!(entry_a["displayName"], "GPT-5.6-Sol / Provider A");
        assert_eq!(entry_b["displayName"], "GPT-5.6-Sol / Provider B");
    }

    #[test]
    fn official_catalog_display_name_has_no_provider_suffix() {
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );

        let (model, entry) = namespace_catalog_entry(
            &official,
            "gpt-5.6-sol",
            json!({ "displayName": "GPT-5.6-Sol" }),
        );

        assert_eq!(model, "gpt-5.6-sol");
        assert_eq!(entry["displayName"], "GPT-5.6-Sol");
    }

    #[test]
    fn aggregate_stats_reads_structured_routes() {
        let provider = Provider::with_id(
            CODEX_AGGREGATE_PROVIDER_ID.to_string(),
            "Codex Multi Provider".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "gpt-5.6-sol/provider-a" },
                        { "model": "gpt-5.6-sol/provider-b" }
                    ]
                },
                "codexAggregateRoutes": {
                    "gpt-5.6-sol/provider-a": {
                        "providerId": "provider-a",
                        "model": "gpt-5.6-sol"
                    },
                    "gpt-5.6-sol/provider-b": {
                        "providerId": "provider-b",
                        "model": "gpt-5.6-sol"
                    }
                }
            }),
            None,
        );

        assert_eq!(aggregate_provider_stats(&provider), (2, 2));
    }

    #[test]
    fn model_excludes_roundtrip() {
        let db = Database::memory().expect("in-memory database");

        save_codex_aggregation_model_excludes(
            &db,
            "provider-a",
            &[String::from("model-b"), String::from("model-a")],
        )
        .expect("save excludes");
        assert_eq!(
            codex_aggregation_model_excludes(&db, "provider-a").expect("read excludes"),
            vec!["model-a", "model-b"]
        );
        assert_eq!(
            codex_aggregation_all_model_excludes(&db).expect("all excludes")["provider-a"],
            vec!["model-a", "model-b"]
        );

        // 清空该家后整个设置回到空串（默认全收）
        save_codex_aggregation_model_excludes(&db, "provider-a", &[]).expect("clear excludes");
        assert!(codex_aggregation_model_excludes(&db, "provider-a")
            .expect("read excludes")
            .is_empty());
        assert_eq!(
            db.get_setting(CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING)
                .expect("get setting")
                .as_deref(),
            Some("")
        );
    }

    #[tokio::test]
    async fn aggregate_build_applies_model_excludes_to_third_party() {
        let db = Database::memory().expect("in-memory database");
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        let provider_a = Provider::with_id(
            "provider-a".to_string(),
            "Provider A".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "a" },
                "config": "",
                "modelCatalog": {
                    "models": [
                        { "model": "model-a1", "displayName": "Model A1" },
                        { "model": "model-a2", "displayName": "Model A2" }
                    ]
                }
            }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");
        db.save_provider(AppType::Codex.as_str(), &provider_a)
            .expect("save provider a");
        db.set_setting(
            CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING,
            r#"["provider-a"]"#,
        )
        .expect("save source selection");
        db.set_setting(
            CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING,
            r#"{"provider-a":["model-a1"]}"#,
        )
        .expect("save model excludes");

        let build = build_codex_aggregate_provider(&db)
            .await
            .expect("build aggregate");
        let models = build
            .provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .expect("model catalog");

        assert_eq!(build.model_count, 1);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], "model-a2/Provider A");
        let routes = build.provider.settings_config["codexAggregateRoutes"]
            .as_object()
            .expect("routes");
        assert!(routes.contains_key("model-a2/Provider A"));
        assert!(!routes.contains_key("model-a1/Provider A"));
    }

    /// 官方源模型级过滤：从 models_cache.json 中排除指定模型，其余保留原名进目录。
    #[tokio::test]
    #[serial_test::serial]
    async fn aggregate_build_applies_model_excludes_to_official() {
        let dir = tempfile::tempdir().expect("create isolated home");
        let codex_dir = dir.path().join(".codex");
        fs::create_dir_all(&codex_dir).expect("create .codex dir");
        fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[
                {"slug":"gpt-5.5","display_name":"GPT-5.5"},
                {"slug":"gpt-6-astra","display_name":"GPT-6-Astra"}
            ]}"#,
        )
        .expect("write models cache");
        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        seed_official_catalog(vec![
            json!({"slug": "gpt-5.5", "display_name": "GPT-5.5"}),
            json!({"slug": "gpt-6-astra", "display_name": "GPT-6-Astra"}),
        ]);

        let db = Database::memory().expect("in-memory database");
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");
        db.set_setting(
            CODEX_AGGREGATE_SOURCE_PROVIDERS_SETTING,
            r#"["codex-official"]"#,
        )
        .expect("save source selection");
        db.set_setting(
            CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING,
            r#"{"codex-official":["gpt-5.5"]}"#,
        )
        .expect("save model excludes");

        let result = build_codex_aggregate_provider(&db).await;

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();

        let build = result.expect("build aggregate");
        let models = build
            .provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .expect("model catalog");
        assert_eq!(build.model_count, 1);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], "gpt-6-astra");
        let routes = build.provider.settings_config["codexAggregateRoutes"]
            .as_object()
            .expect("routes");
        assert!(routes.contains_key("gpt-6-astra"));
        assert!(!routes.contains_key("gpt-5.5"));
        assert!(build.warnings.is_empty());
    }

    /// 官方模型被用户全部过滤时不算"官方源为空"：允许重建（其他来源仍可聚合），
    /// 但附 warning 提醒官方模型未纳入。
    #[tokio::test]
    #[serial_test::serial]
    async fn aggregate_build_allows_fully_excluded_official_with_warning() {
        let dir = tempfile::tempdir().expect("create isolated home");
        let codex_dir = dir.path().join(".codex");
        fs::create_dir_all(&codex_dir).expect("create .codex dir");
        fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.5","display_name":"GPT-5.5"}]}"#,
        )
        .expect("write models cache");
        let original_home = std::env::var_os("CC_SWITCH_TEST_HOME");
        std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
        let _ = crate::settings::reload_settings();

        seed_official_catalog(vec![json!({"slug": "gpt-5.5", "display_name": "GPT-5.5"})]);

        let db = Database::memory().expect("in-memory database");
        let official = Provider::with_id(
            CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        let provider_a = Provider::with_id(
            "provider-a".to_string(),
            "Provider A".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "a" },
                "config": "",
                "modelCatalog": {
                    "models": [{ "model": "model-a", "displayName": "Model A" }]
                }
            }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &official)
            .expect("save official");
        db.save_provider(AppType::Codex.as_str(), &provider_a)
            .expect("save provider a");
        db.set_setting(
            CODEX_AGGREGATE_MODEL_EXCLUDES_SETTING,
            r#"{"codex-official":["gpt-5.5"]}"#,
        )
        .expect("save model excludes");

        let result = build_codex_aggregate_provider(&db).await;

        match &original_home {
            Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();

        let build = result.expect("build aggregate");
        let models = build
            .provider
            .settings_config
            .pointer("/modelCatalog/models")
            .and_then(Value::as_array)
            .expect("model catalog");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model"], "model-a/Provider A");
        assert!(build
            .warnings
            .iter()
            .any(|warning| warning.contains("全部过滤")));
    }
}
