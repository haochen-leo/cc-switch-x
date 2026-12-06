//! Query the native `/usage` command; never extract Google tokens or call its private APIs.
use super::subscription::{CredentialStatus, QuotaTier, SubscriptionQuota};
use serde_json::Value;

fn parse_usage(bytes: &[u8]) -> Option<Vec<QuotaTier>> {
    let output: Value = serde_json::from_slice(bytes).ok()?;
    if output["status"] != "SUCCESS" {
        return None;
    }
    let mut tiers = Vec::new();
    for group in output.pointer("/command/data/groups")?.as_array()? {
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let name = match bucket["id"].as_str() {
                Some("gemini-5h") => "agy_gemini_five_hour",
                Some("gemini-weekly") => "agy_gemini_weekly",
                Some("gemini-argon-wtu-weekly") => "agy_gemini_argon_weekly",
                Some("3p-5h") => "agy_third_party_five_hour",
                Some("3p-weekly") => "agy_third_party_weekly",
                _ => continue,
            };
            let Some(remaining) = bucket["remaining_fraction"].as_f64() else {
                continue;
            };
            let remaining = remaining.clamp(0.0, 1.0);
            tiers.push(QuotaTier {
                name: name.into(),
                utilization: (1.0 - remaining) * 100.0,
                resets_at: bucket["reset_time"].as_str().map(str::to_owned),
                used_value_usd: None,
                max_value_usd: None,
            });
        }
    }
    (!tiers.is_empty()).then_some(tiers)
}

pub async fn get_agy_subscription_quota() -> Result<SubscriptionQuota, String> {
    let Some(bin) = crate::agy_config::resolve_binary() else {
        return Ok(SubscriptionQuota::error(
            "agy",
            CredentialStatus::NotFound,
            "未找到 Antigravity CLI（agy）；安装后可查询当前 Google 登录的额度".into(),
        ));
    };
    let settings = crate::agy_config::read_live_settings().map_err(|e| e.to_string())?;
    if settings.get("gateway").is_some() {
        return Ok(SubscriptionQuota::error(
            "agy",
            CredentialStatus::Valid,
            "当前启用了第三方网关；切回官方供应商后可查询 Google 订阅额度".into(),
        ));
    }
    let output = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new(bin);
        command
            .args(["--print", "/usage", "--output-format", "json"])
            .current_dir(std::env::temp_dir())
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env_remove("GEMINI_API_KEY")
            .env_remove("GOOGLE_GEMINI_BASE_URL");
        if let Some(url) = crate::proxy::http_client::get_current_proxy_url() {
            for key in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                command.env(key, &url);
            }
        }
        for key in [
            "URL",
            "API_KEY",
            "WIRE_PROTOCOL",
            "MODELS",
            "HEADERS",
            "CA_CERT",
        ] {
            command.env_remove(format!("AGY_LLM_GATEWAY_{key}"));
        }
        crate::commands::run_background_command_with_timeout(
            command,
            std::time::Duration::from_secs(30),
        )
    })
    .await
    .map_err(|e| e.to_string())??;
    let tiers = output
        .status
        .success()
        .then(|| parse_usage(&output.stdout))
        .flatten();
    let Some(tiers) = tiers else {
        return Ok(SubscriptionQuota::error(
            "agy",
            CredentialStatus::Valid,
            "Antigravity 未返回额度，请确认已在 Antigravity 登录 Google 账号".into(),
        ));
    };
    Ok(SubscriptionQuota {
        tool: "agy".into(),
        credential_status: CredentialStatus::Valid,
        credential_message: None,
        success: true,
        tiers,
        extra_usage: None,
        error: None,
        queried_at: Some(chrono::Utc::now().timestamp_millis()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_native_quota_buckets_without_failing_on_unknown_entries() {
        let output = serde_json::json!({"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[
            {"id":"gemini-5h","remaining_fraction":0.75,"reset_time":"2026-12-03T00:00:00Z"},
            {"id":"3p-weekly","remaining_fraction":0.4},
            {"id":"future-bucket","remaining_fraction":0.9},
            {"id":"gemini-weekly"}
        ]}]}}});
        let tiers = parse_usage(&serde_json::to_vec(&output).unwrap()).unwrap();
        assert_eq!(tiers.len(), 2);
        assert_eq!(tiers[0].name, "agy_gemini_five_hour");
        assert_eq!(tiers[0].utilization, 25.0);
        assert_eq!(tiers[1].utilization, 60.0);
        assert!(parse_usage(br#"{"status":"ERROR"}"#).is_none());
    }
}
