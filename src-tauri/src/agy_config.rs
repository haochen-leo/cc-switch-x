//! Antigravity CLI / Desktop share the Enterprise Gateway in ~/.gemini/config/config.json.
//! Backported from upstream's agy projection; login credentials remain owned by Antigravity.
use std::path::PathBuf;

use serde_json::{json, Map, Value};

use crate::config::{atomic_write_private, get_home_dir, read_json_file};
use crate::error::AppError;
use crate::provider::Provider;

pub const GOOGLE_API_URL: &str = "https://generativelanguage.googleapis.com";

pub fn config_dir() -> PathBuf {
    get_home_dir().join(".gemini/config")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn session_roots() -> Vec<PathBuf> {
    let gemini = get_home_dir().join(".gemini");
    vec![
        gemini.join("antigravity-cli/brain"),
        gemini.join("antigravity/brain"),
    ]
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn projection(provider: &Provider) -> Result<Value, AppError> {
    if !provider.settings_config.is_object() {
        return Err(AppError::InvalidInput(
            "Antigravity 配置必须是 JSON 对象".into(),
        ));
    }
    if provider.category.as_deref() == Some("official") {
        return Ok(json!({}));
    }
    let settings = &provider.settings_config;
    let key = text(settings, "/env/GEMINI_API_KEY")
        .ok_or_else(|| AppError::InvalidInput("Antigravity 第三方供应商需要 API Key".into()))?;
    if key.contains(['\r', '\n']) {
        return Err(AppError::InvalidInput("API Key 不能包含换行".into()));
    }
    let protocol = text(settings, "/gateway/wireProtocol").unwrap_or("genai");
    if !matches!(protocol, "genai" | "openai") {
        return Err(AppError::InvalidInput(
            "Antigravity 支持 Gemini 原生或 OpenAI Chat Completions 协议".into(),
        ));
    }
    let endpoint = text(settings, "/env/GOOGLE_GEMINI_BASE_URL");
    if protocol == "openai" && endpoint.is_none() {
        return Err(AppError::InvalidInput("OpenAI 兼容协议需要接口地址".into()));
    }
    let mut endpoint = endpoint
        .unwrap_or(GOOGLE_API_URL)
        .trim_end_matches('/')
        .to_string();
    // Antigravity appends the protocol path itself; keep only the gateway base URL.
    for suffix in ["/v1beta", "/v1"] {
        if let Some(base) = endpoint.strip_suffix(suffix) {
            endpoint = base.to_string();
            break;
        }
    }
    let url = reqwest::Url::parse(&endpoint)
        .map_err(|_| AppError::InvalidInput("Antigravity 接口地址无效".into()))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(AppError::InvalidInput(
            "接口地址必须使用 HTTP 或 HTTPS".into(),
        ));
    }
    let mut headers = settings
        .pointer("/gateway/customHeaders")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if headers.iter().any(|(name, value)| {
        reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
            || value
                .as_str()
                .is_none_or(|v| reqwest::header::HeaderValue::from_str(v).is_err())
    }) {
        return Err(AppError::InvalidInput("自定义请求头无效".into()));
    }
    if protocol == "genai"
        && !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("x-goog-api-key"))
    {
        headers.insert("x-goog-api-key".into(), json!(key));
    }
    let mut gateway = json!({"enabled":true,"url":endpoint,"apiKey":key,"wireProtocol":protocol});
    if !headers.is_empty() {
        gateway["customHeaders"] = Value::Object(headers);
    }
    let mut result = json!({"gateway":gateway});
    if let Some(models) = settings.pointer("/gateway/models") {
        let ids = models
            .as_array()
            .ok_or_else(|| AppError::InvalidInput("模型列表必须是数组".into()))?;
        let mut list = Vec::new();
        for id in ids {
            let id = id
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| AppError::InvalidInput("模型 ID 不能为空".into()))?;
            let mut entry = settings
                .pointer("/gateway/modelOptions")
                .and_then(|m| m.get(id))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let context = entry.get("maxTokens").and_then(Value::as_u64);
            let output = entry.get("maxOutputTokens").and_then(Value::as_u64);
            let family = id.to_ascii_lowercase();
            // Native agy cannot infer context limits for other model families and refuses to send.
            if !["gemini", "claude", "gpt"]
                .iter()
                .any(|name| family.contains(name))
                && context.is_none_or(|n| n == 0)
            {
                return Err(AppError::InvalidInput(format!(
                    "模型 {id} 需要填写上下文长度"
                )));
            }
            if let Some(output) = output {
                if output == 0 || context.is_none_or(|context| output > context / 2) {
                    return Err(AppError::InvalidInput(format!(
                        "模型 {id} 的上下文必须至少为输出上限的两倍"
                    )));
                }
            }
            // agy's OpenAI gateway does not transmit image bytes, even when this flag is set.
            if protocol == "openai" {
                entry.remove("supportsImages");
            }
            entry.insert("modelId".into(), json!(id));
            list.push(Value::Object(entry));
        }
        if let Some(first) = ids.first().and_then(Value::as_str) {
            let default = text(settings, "/gateway/defaultModel").unwrap_or(first);
            if !ids.iter().any(|id| id.as_str() == Some(default)) {
                return Err(AppError::InvalidInput("默认模型必须在模型列表中".into()));
            }
            result["models"] = json!({"defaultModelId":default,"list":list});
        }
    }
    Ok(result)
}

pub fn read_live_settings() -> Result<Value, AppError> {
    let path = config_path();
    if !path.exists() {
        return Ok(json!({}));
    }
    let config: Value = read_json_file(&path)?;
    if !config.is_object() {
        return Err(AppError::InvalidInput(
            "Antigravity config.json 必须是 JSON 对象".into(),
        ));
    }
    let Some(gateway) = config.get("gateway").filter(|g| g["enabled"] == true) else {
        return Ok(json!({}));
    };
    let mut options = gateway.as_object().cloned().unwrap_or_default();
    // 自动补的认证头不回存，否则编辑 API Key 后会继续携带旧值。
    if let Some(headers) = options
        .get_mut("customHeaders")
        .and_then(Value::as_object_mut)
    {
        headers.retain(|name, value| {
            !name.eq_ignore_ascii_case("x-goog-api-key") || value != &gateway["apiKey"]
        });
    }
    for key in ["enabled", "url", "apiKey"] {
        options.remove(key);
    }
    if let Some(models) = config["models"]["list"].as_array() {
        options.insert(
            "models".into(),
            json!(models
                .iter()
                .filter_map(|m| m["modelId"].as_str())
                .collect::<Vec<_>>()),
        );
        let mut model_options = Map::new();
        for model in models {
            if let (Some(id), Some(object)) = (model["modelId"].as_str(), model.as_object()) {
                let mut fields = object.clone();
                fields.remove("modelId");
                model_options.insert(id.into(), Value::Object(fields));
            }
        }
        options.insert("modelOptions".into(), Value::Object(model_options));
        if let Some(default) = config["models"].get("defaultModelId") {
            options.insert("defaultModel".into(), default.clone());
        }
    }
    Ok(
        json!({"env":{"GEMINI_API_KEY":gateway["apiKey"],"GOOGLE_GEMINI_BASE_URL":gateway["url"]},"gateway":options}),
    )
}

pub fn write_live(provider: &Provider) -> Result<(), AppError> {
    let projection = projection(provider)?;
    let path = config_path();
    if !path.exists() && provider.category.as_deref() == Some("official") {
        return Ok(());
    }
    let mut config: Value = if path.exists() {
        read_json_file(&path)?
    } else {
        json!({})
    };
    let root = config
        .as_object_mut()
        .ok_or_else(|| AppError::InvalidInput("Antigravity config.json 必须是 JSON 对象".into()))?;
    // Only these keys belong to provider switching; plugins, userSettings and login stay native.
    root.remove("gateway");
    root.remove("models");
    root.extend(projection.as_object().expect("projection object").clone());
    let bytes = serde_json::to_vec_pretty(&config).map_err(|e| AppError::Config(e.to_string()))?;
    atomic_write_private(&path, &bytes)
}

pub fn resolve_binary() -> Option<PathBuf> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let mut dirs = vec![
        get_home_dir().join(".local/bin"),
        get_home_dir().join(".gemini/bin"),
    ];
    if cfg!(windows) {
        if let Some(local) = dirs::data_local_dir() {
            dirs.push(local.join("agy/bin"));
        }
    } else {
        dirs.extend([
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ]);
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.splice(
            0..0,
            std::env::split_paths(&path).filter(|p| !p.as_os_str().is_empty()),
        );
    }
    dirs.into_iter().map(|dir| dir.join(name)).find(|path| {
        if !path.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            return path
                .metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0);
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom() -> Provider {
        Provider::with_id(
            "gateway".into(),
            "Gateway".into(),
            json!({
                "env": {"GEMINI_API_KEY":"test-key", "GOOGLE_GEMINI_BASE_URL":"https://relay.example/v1"},
                "gateway": {"wireProtocol":"openai", "models":["deepseek-chat"], "defaultModel":"deepseek-chat",
                    "modelOptions":{"deepseek-chat":{"maxTokens":128000,"maxOutputTokens":32000,"supportsImages":true}}}
            }),
            None,
        )
    }

    #[test]
    #[serial_test::serial]
    fn gateway_roundtrip_preserves_native_settings_and_official_login() {
        let _home = crate::test_support::TestHome::new();
        let native =
            json!({"plugins":{"test":true},"sidecars":["native"],"userSettings":{"theme":"dark"}});
        crate::config::write_json_file(&config_path(), &native).unwrap();
        let provider = custom();
        write_live(&provider).unwrap();
        let saved: Value = read_json_file(&config_path()).unwrap();
        assert_eq!(saved["plugins"], native["plugins"]);
        assert_eq!(saved["sidecars"], native["sidecars"]);
        assert_eq!(saved["userSettings"], native["userSettings"]);
        assert_eq!(saved["gateway"]["url"], "https://relay.example");
        assert!(saved["models"]["list"][0].get("supportsImages").is_none());
        assert_eq!(
            read_live_settings().unwrap()["gateway"]["models"],
            json!(["deepseek-chat"])
        );
        let mut genai = custom();
        genai.settings_config["gateway"]["wireProtocol"] = json!("genai");
        write_live(&genai).unwrap();
        let mut imported = read_live_settings().unwrap();
        assert!(imported["gateway"]["customHeaders"]
            .get("x-goog-api-key")
            .is_none());
        imported["env"]["GEMINI_API_KEY"] = json!("updated-key");
        genai.settings_config = imported;
        assert_eq!(
            projection(&genai).unwrap()["gateway"]["customHeaders"]["x-goog-api-key"],
            "updated-key"
        );
        let mut official = Provider::with_id("official".into(), "Official".into(), json!({}), None);
        official.category = Some("official".into());
        write_live(&official).unwrap();
        assert_eq!(read_json_file::<Value>(&config_path()).unwrap(), native);
        assert_eq!(read_live_settings().unwrap(), json!({}));
        std::fs::remove_file(config_path()).unwrap();
        write_live(&official).unwrap();
        assert!(!config_path().exists());
    }

    #[test]
    fn gateway_validates_model_limits_and_protocol_capabilities() {
        let mut provider = custom();
        provider.settings_config["gateway"]["wireProtocol"] = json!("genai");
        let projected = projection(&provider).unwrap();
        assert_eq!(
            projected["gateway"]["customHeaders"]["x-goog-api-key"],
            "test-key"
        );
        assert_eq!(projected["models"]["list"][0]["supportsImages"], true);
        provider.settings_config["gateway"]["modelOptions"]["deepseek-chat"]["maxTokens"] =
            json!(48000);
        assert!(projection(&provider).is_err());
        provider.settings_config["gateway"]["modelOptions"]["deepseek-chat"] = json!({});
        assert!(projection(&provider).is_err());
        provider.settings_config["env"]["GEMINI_API_KEY"] = json!("bad\nkey");
        assert!(projection(&provider).is_err());
    }
}
