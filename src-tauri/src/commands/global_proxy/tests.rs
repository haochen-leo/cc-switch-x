//! 使用真实 TCP 回环连接验证扫描和候选 URL，不依赖外网或固定端口。

use super::*;
use std::io;
use std::net::SocketAddr;
use tokio::io::{copy_bidirectional, AsyncBufReadExt, BufReader};
use tokio::task::{JoinHandle, JoinSet};

#[derive(Clone, Copy)]
enum Protocols {
    Http,
    Socks5,
    Mixed,
    Web,
    WebCloseDelimited,
    AuthenticatedSocks5,
    Silent,
}

/// 持有真实监听及其连接任务；测试结束或失败时一起取消，避免遗留后台服务。
struct LocalServer {
    port: u16,
    task: JoinHandle<()>,
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LocalServer {
    /// 启动可转发的 HTTP CONNECT / SOCKS5 服务；Web 模式始终返回普通 200 页面，
    /// 用于证明仅检查 TCP 连接甚至 HTTP 状态码都不足以识别代理。
    async fn start(protocols: Protocols, remote_dns_target: Option<u16>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break };
                        connections.spawn(async move {
                            // 协议不匹配时主动断开是正常结果；测试失败由客户端断言报告。
                            let _ = serve_connection(socket, protocols, remote_dns_target).await;
                        });
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Self { port, task }
    }
}

/// 先读取协议首字节再分流，mixed 必须在同一真实端口同时处理两种连接。
async fn serve_connection(
    mut socket: TcpStream,
    protocols: Protocols,
    remote_dns_target: Option<u16>,
) -> io::Result<()> {
    if matches!(protocols, Protocols::Silent) {
        return std::future::pending().await;
    }
    let mut first = [0];
    socket.peek(&mut first).await?;
    if matches!(protocols, Protocols::Web | Protocols::WebCloseDelimited) {
        let mut request = [0; 1024];
        socket.read(&mut request).await?;
        let response: &[u8] = if matches!(protocols, Protocols::WebCloseDelimited) {
            b"HTTP/1.0 200 OK\r\n\r\nJava"
        } else {
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nJava"
        };
        socket.write_all(response).await?;
        return Ok(());
    }
    match (first[0], protocols) {
        (5, Protocols::Socks5 | Protocols::Mixed | Protocols::AuthenticatedSocks5) => {
            serve_socks5(socket, protocols, remote_dns_target).await
        }
        (b'C', Protocols::Http | Protocols::Mixed) => serve_http_connect(socket).await,
        _ => Ok(()),
    }
}

/// 实际连接 CONNECT 指定的回环目标，再返回成功并双向转发；不是只写一行成功响应。
/// 分片写出响应头，覆盖客户端不能假设一次 read 就能读完整握手的时序。
async fn serve_http_connect(mut socket: TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(&mut socket);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let target: SocketAddr = request_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| io::Error::other("missing CONNECT target"))?
        .parse()
        .map_err(io::Error::other)?;
    if !target.ip().is_loopback() {
        return Err(io::Error::other("only loopback forwarding is allowed"));
    }
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut upstream = TcpStream::connect(target).await?;
    socket.write_all(b"HTTP/1.1 200").await?;
    tokio::task::yield_now().await;
    socket.write_all(b" OK\r\n\r\n").await?;
    copy_bidirectional(&mut socket, &mut upstream).await?;
    Ok(())
}

/// 实现免认证协商、CONNECT 及双向转发；只在测试代理内部为保留的 .invalid 域名
/// 映射本地目标，因此若候选错误地使用 socks5，本地 DNS 会失败，无法拿到页面。
async fn serve_socks5(
    mut socket: TcpStream,
    protocols: Protocols,
    remote_dns_target: Option<u16>,
) -> io::Result<()> {
    let mut greeting = [0; 3];
    socket.read_exact(&mut greeting).await?;
    if greeting != [5, 1, 0] {
        return Err(io::Error::other("unexpected SOCKS5 greeting"));
    }
    if matches!(protocols, Protocols::AuthenticatedSocks5) {
        socket.write_all(&[5, 0xff]).await?;
        return Ok(());
    }
    // 延迟超过旧 TCP 检测的 100ms，并把两字节协商结果分开发送。
    socket.write_all(&[5]).await?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    socket.write_all(&[0]).await?;

    let mut request = [0; 4];
    socket.read_exact(&mut request).await?;
    if request != [5, 1, 0, 3] {
        return Err(io::Error::other("expected SOCKS5 CONNECT with remote DNS"));
    }
    let len = socket.read_u8().await?;
    let mut host = vec![0; len as usize];
    socket.read_exact(&mut host).await?;
    let port = socket.read_u16().await?;
    if host != b"proxy-scan.invalid" || remote_dns_target != Some(port) {
        return Err(io::Error::other("unexpected remote DNS target"));
    }
    let mut upstream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    socket.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await?;
    copy_bidirectional(&mut socket, &mut upstream).await?;
    Ok(())
}

#[tokio::test]
async fn pure_http_proxy_only_returns_http() {
    let proxy = LocalServer::start(Protocols::Http, None).await;
    let found = scan_proxy_ports(&[proxy.port]).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].proxy_type, "http");
    assert_eq!(found[0].url, format!("http://127.0.0.1:{}", proxy.port));
    assert_eq!(found[0].port, proxy.port);
}

#[tokio::test]
async fn pure_socks5_proxy_only_returns_socks5h() {
    let proxy = LocalServer::start(Protocols::Socks5, None).await;
    let found = scan_proxy_ports(&[proxy.port]).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].proxy_type, "socks5");
    assert_eq!(found[0].url, format!("socks5h://127.0.0.1:{}", proxy.port));
    assert_eq!(found[0].port, proxy.port);
    let serialized = serde_json::to_value(&found[0]).unwrap();
    assert_eq!(serialized["proxyType"], "socks5");
    assert_eq!(serialized["url"], found[0].url);
}

#[tokio::test]
async fn mixed_proxy_returns_both_verified_protocols_in_order() {
    let proxy = LocalServer::start(Protocols::Mixed, None).await;
    let found = scan_proxy_ports(&[proxy.port]).await;
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].proxy_type, "http");
    assert_eq!(found[1].proxy_type, "socks5");
    assert_eq!(found[1].url, format!("socks5h://127.0.0.1:{}", proxy.port));
}

#[tokio::test]
async fn ordinary_http_200_service_is_not_a_proxy() {
    for protocols in [Protocols::Web, Protocols::WebCloseDelimited] {
        let web = LocalServer::start(protocols, None).await;
        assert!(scan_proxy_ports(&[web.port]).await.is_empty());
    }
}

#[tokio::test]
async fn socks5_requiring_authentication_is_not_an_unauthenticated_candidate() {
    let proxy = LocalServer::start(Protocols::AuthenticatedSocks5, None).await;
    assert!(scan_proxy_ports(&[proxy.port]).await.is_empty());
}

#[tokio::test]
async fn scan_keeps_port_order_despite_different_handshake_durations() {
    let socks = LocalServer::start(Protocols::Socks5, None).await;
    let http = LocalServer::start(Protocols::Http, None).await;
    let web = LocalServer::start(Protocols::Web, None).await;
    let found = scan_proxy_ports(&[socks.port, web.port, http.port]).await;
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].port, socks.port);
    assert_eq!(found[1].port, http.port);
}

#[tokio::test]
async fn silent_and_closed_ports_finish_without_candidates() {
    let silent = LocalServer::start(Protocols::Silent, None).await;
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    // 所有静默端口若串行扫描会超过 4 秒；真实计时验证整批使用有界并发。
    let ports = [silent.port; SCAN_CONCURRENCY];
    let found = tokio::time::timeout(Duration::from_secs(2), scan_proxy_ports(&ports))
        .await
        .expect("silent probes should run concurrently with a bounded timeout");
    assert!(found.is_empty());
    assert!(scan_proxy_ports(&[closed_port]).await.is_empty());
}

#[tokio::test]
async fn scanned_socks5h_url_reaches_origin_with_proxy_side_dns() {
    let origin = LocalServer::start(Protocols::Web, None).await;
    let proxy = LocalServer::start(Protocols::Socks5, Some(origin.port)).await;
    let found = scan_proxy_ports(&[proxy.port]).await;
    assert_eq!(found.len(), 1);
    // 使用扫描原样返回的 URL 构造真实 reqwest 客户端，验证候选不是仅字符串正确。
    let client = reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(&found[0].url).unwrap())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let response = client
        .get(format!("http://proxy-scan.invalid:{}/", origin.port))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "Java");
}

#[test]
fn common_ports_include_clash_variants_and_previous_candidates() {
    for port in [7890, 7891, 7897, 7899, 1080, 8080, 8888, 3128, 10808, 10809] {
        assert!(
            PROXY_PORTS.contains(&port),
            "missing common proxy port {port}"
        );
    }
    let mut unique = PROXY_PORTS.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), PROXY_PORTS.len());
}
