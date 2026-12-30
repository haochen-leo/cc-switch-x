//! 全局出站代理相关命令
//!
//! 提供获取、设置和测试全局代理的 Tauri 命令。

use crate::proxy::http_client;
use crate::store::AppState;
use futures::{stream, StreamExt};
use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 获取全局代理 URL
///
/// 返回当前配置的代理 URL，null 表示直连。
#[tauri::command]
pub fn get_global_proxy_url(state: tauri::State<'_, AppState>) -> Result<Option<String>, String> {
    let result = state.db.get_global_proxy_url().map_err(|e| e.to_string())?;
    log::debug!(
        "[GlobalProxy] [GP-010] Read from database: {}",
        result
            .as_ref()
            .map(|u| http_client::mask_url(u))
            .unwrap_or_else(|| "None".to_string())
    );
    Ok(result)
}

/// 设置全局代理 URL
///
/// - 传入非空字符串：启用代理
/// - 传入空字符串：清除代理（直连）
///
/// 执行顺序：先验证 → 写 DB → 再应用
/// 这样确保 DB 写失败时不会出现运行态与持久化不一致的问题
#[tauri::command]
pub fn set_global_proxy_url(state: tauri::State<'_, AppState>, url: String) -> Result<(), String> {
    // 调试：显示接收到的 URL 信息（不包含敏感内容）
    let has_auth = url.contains('@') && (url.starts_with("http://") || url.starts_with("socks"));
    log::debug!(
        "[GlobalProxy] [GP-011] Received URL: length={}, has_auth={}",
        url.len(),
        has_auth
    );

    let url_opt = if url.trim().is_empty() {
        None
    } else {
        Some(url.as_str())
    };

    // 1. 先验证代理配置是否有效（不应用）
    http_client::validate_proxy(url_opt)?;

    // 2. 验证成功后保存到数据库
    state
        .db
        .set_global_proxy_url(url_opt)
        .map_err(|e| e.to_string())?;

    // 3. DB 写入成功后再应用到运行态
    http_client::apply_proxy(url_opt)?;

    log::info!(
        "[GlobalProxy] [GP-009] Configuration updated: {}",
        url_opt
            .map(http_client::mask_url)
            .unwrap_or_else(|| "direct connection".to_string())
    );

    Ok(())
}

/// 代理测试结果
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyTestResult {
    /// 是否连接成功
    pub success: bool,
    /// 延迟（毫秒）
    pub latency_ms: u64,
    /// 错误信息
    pub error: Option<String>,
}

/// 测试代理连接
///
/// 通过指定的代理 URL 发送测试请求，返回连接结果和延迟。
/// 使用多个测试目标，任一成功即认为代理可用。
#[tauri::command]
pub async fn test_proxy_url(url: String) -> Result<ProxyTestResult, String> {
    if url.trim().is_empty() {
        return Err("Proxy URL is empty".to_string());
    }

    let start = Instant::now();

    // 构建带代理的临时客户端
    let proxy = reqwest::Proxy::all(&url).map_err(|e| format!("Invalid proxy URL: {e}"))?;

    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("Failed to build client: {e}"))?;

    // 使用多个测试目标，提高兼容性
    // 优先使用 httpbin（专门用于 HTTP 测试），回退到其他公共端点
    let test_urls = [
        "https://httpbin.org/get",
        "https://www.google.com",
        "https://api.anthropic.com",
    ];

    let mut last_error = None;

    for test_url in test_urls {
        match client.head(test_url).send().await {
            Ok(resp) => {
                let latency = start.elapsed().as_millis() as u64;
                log::debug!(
                    "[GlobalProxy] Test successful: {} -> {} via {} ({}ms)",
                    http_client::mask_url(&url),
                    test_url,
                    resp.status(),
                    latency
                );
                return Ok(ProxyTestResult {
                    success: true,
                    latency_ms: latency,
                    error: None,
                });
            }
            Err(e) => {
                log::debug!("[GlobalProxy] Test to {test_url} failed: {e}");
                last_error = Some(e);
            }
        }
    }

    // 所有测试目标都失败
    let latency = start.elapsed().as_millis() as u64;
    let error_msg = last_error
        .map(|e| e.to_string())
        .unwrap_or_else(|| "All test targets failed".to_string());

    log::debug!(
        "[GlobalProxy] Test failed: {} -> {} ({}ms)",
        http_client::mask_url(&url),
        error_msg,
        latency
    );

    Ok(ProxyTestResult {
        success: false,
        latency_ms: latency,
        error: Some(error_msg),
    })
}

/// 获取当前出站代理状态
///
/// 返回当前是否启用了出站代理以及代理 URL。
#[tauri::command]
pub fn get_upstream_proxy_status() -> UpstreamProxyStatus {
    let url = http_client::get_current_proxy_url();
    UpstreamProxyStatus {
        enabled: url.is_some(),
        proxy_url: url,
    }
}

/// 出站代理状态信息
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamProxyStatus {
    /// 是否启用代理
    pub enabled: bool,
    /// 代理 URL
    pub proxy_url: Option<String>,
}

/// 检测到的代理信息
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedProxy {
    /// 代理 URL；SOCKS5 使用 socks5h，让代理解析目标域名。
    pub url: String,
    /// 代理类型 (http/socks5)，保留现有前端契约，与 URL scheme 区分。
    pub proxy_type: String,
    /// 端口
    pub port: u16,
}

/// 常见代理端口仅用于缩小扫描范围，协议必须逐个握手确认，不能由端口号推断。
const PROXY_PORTS: &[u16] = &[7890, 7891, 7897, 7899, 1080, 8080, 8888, 3128, 10808, 10809];
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const SCAN_CONCURRENCY: usize = 8;

/// 扫描本地代理
///
/// 在常见 IPv4 回环端口独立探测 HTTP 和免认证 SOCKS5，mixed 仅在两种握手都成功时返回。
/// 扫描不读写代理配置，也不测试外网可达性；候选的实际出站能力仍由 test_proxy_url 检查。
#[tauri::command]
pub async fn scan_local_proxies() -> Vec<DetectedProxy> {
    scan_proxy_ports(PROXY_PORTS).await
}

/// 扫描给定端口，内部入口也供真实回环测试使用，避免测试占用用户的固定代理端口。
///
/// 临时监听只作为 CONNECT 的本地目标，整个扫描期间保持存活，随后随作用域关闭；
/// 这里只确认隧道握手，不传业务数据，无需启动常驻服务或依赖外部 DNS/网络。
/// 每个端口的两种协议使用独立连接并行探测，单次连接及完整握手共享 500ms 预算。
async fn scan_proxy_ports(ports: &[u16]) -> Vec<DetectedProxy> {
    let target = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
        Ok(listener) => listener,
        Err(error) => {
            log::warn!("[GlobalProxy] Cannot bind local scan target: {error}");
            return Vec::new();
        }
    };
    let target_addr = match target.local_addr() {
        Ok(addr) => addr,
        Err(error) => {
            log::warn!("[GlobalProxy] Cannot read local scan target: {error}");
            return Vec::new();
        }
    };

    stream::iter(ports.iter().copied())
        .map(|port| async move {
            let (http, socks5) = tokio::join!(
                probe_proxy(port, Some(target_addr)),
                probe_proxy(port, None),
            );
            let mut found = Vec::new();
            for (supported, proxy_type, scheme) in
                [(http, "http", "http"), (socks5, "socks5", "socks5h")]
            {
                if supported {
                    found.push(DetectedProxy {
                        url: format!("{scheme}://127.0.0.1:{port}"),
                        proxy_type: proxy_type.to_string(),
                        port,
                    });
                }
            }
            found
        })
        // 保持既有端口顺序和同端口 HTTP 优先的展示顺序，同时限制连接数量。
        .buffered(SCAN_CONCURRENCY)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// 在单次超时预算内连接并握手；HTTP 传入 CONNECT 目标，SOCKS5 不需要访问目标。
/// 失败、拒绝认证和超时都只排除当前协议，不影响同端口另一种协议或其它端口。
async fn probe_proxy(port: u16, http_target: Option<std::net::SocketAddr>) -> bool {
    tokio::time::timeout(PROBE_TIMEOUT, async {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let mut socket = TcpStream::connect(addr).await?;
        if let Some(target) = http_target {
            probe_http_connect(&mut socket, target).await
        } else {
            // 只声明免认证方式；需要用户名/密码的服务不能直接作为可用候选返回。
            socket.write_all(&[5, 1, 0]).await?;
            let mut response = [0; 2];
            socket.read_exact(&mut response).await?;
            Ok(response == [5, 0])
        }
    })
    .await
    .is_ok_and(|result: std::io::Result<bool>| result.unwrap_or(false))
}

/// 完整读取并解析 CONNECT 响应头，兼容 TCP 分片；普通 HTTP 服务的 4xx 或带正文的
/// 200 响应不能证明支持代理。成功 CONNECT 按 HTTP 规范不得携带正文长度或分块头，
/// 因此不依赖易变的 reason phrase，也不把普通页面响应或认证挑战视为免认证隧道。
async fn probe_http_connect(
    socket: &mut TcpStream,
    target: std::net::SocketAddr,
) -> std::io::Result<bool> {
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    socket.write_all(request.as_bytes()).await?;

    let mut buffer = [0; 8192];
    let mut filled = 0;
    while filled < buffer.len() {
        let read = socket.read(&mut buffer[filled..]).await?;
        if read == 0 {
            return Ok(false);
        }
        filled += read;

        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut response = httparse::Response::new(&mut headers);
        match response.parse(&buffer[..filled]) {
            Ok(httparse::Status::Complete(header_len)) => {
                // 本地目标不发送数据，成功隧道此时只应有响应头；同时排除没有长度头、
                // 直接附带页面正文的普通 HTTP/1.0 响应。
                return Ok(header_len == filled
                    && response.code.is_some_and(|code| (200..300).contains(&code))
                    && !response.headers.iter().any(|header| {
                        header.name.eq_ignore_ascii_case("content-length")
                            || header.name.eq_ignore_ascii_case("transfer-encoding")
                    }));
            }
            Ok(httparse::Status::Partial) => continue,
            Err(_) => return Ok(false),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
