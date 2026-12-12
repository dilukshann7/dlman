//! The proxy configured in settings must carry engine traffic.

use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

/// A stand-in HTTP proxy that records each request line and answers "ok".
async fn proxy() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..n]).into_owned();
                log.lock().await.push(request.lines().next().unwrap_or_default().to_owned());
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            });
        }
    });
    (address, seen)
}

#[tokio::test]
async fn saved_proxy_carries_engine_requests_across_restarts() {
    let (address, seen) = proxy().await;
    let root = tempfile::tempdir().unwrap();
    let core = crate::DlmanCore::new(root.path().into()).await.unwrap();
    let mut settings = core.get_settings().await;
    settings.proxy.mode = "manual".into();
    settings.proxy.http_proxy = Some(address);
    settings.proxy.no_proxy = Some("bypass.invalid".into());
    core.update_settings(settings).await.unwrap();

    let client = core.download_manager.scoped_client();
    assert_eq!(client.get("http://origin.invalid/a").send().await.unwrap().text().await.unwrap(), "ok");
    assert_eq!(seen.lock().await.as_slice(), ["GET http://origin.invalid/a HTTP/1.1"]);
    // A bypassed host is contacted directly, which fails to resolve.
    assert!(client.get("http://bypass.invalid/b").send().await.is_err());
    assert_eq!(seen.lock().await.len(), 1, "bypassed hosts must not use the proxy");
    drop(client);
    core.scheduler.stop().await;
    drop(core);

    let reopened = crate::DlmanCore::new(root.path().into()).await.unwrap();
    let client = reopened.download_manager.scoped_client();
    client.get("http://origin.invalid/c").send().await.unwrap();
    assert_eq!(seen.lock().await.last().unwrap(), "GET http://origin.invalid/c HTTP/1.1");
    reopened.scheduler.stop().await;
}

#[tokio::test]
async fn an_unusable_proxy_is_rejected_before_it_is_saved() {
    let root = tempfile::tempdir().unwrap();
    let core = crate::DlmanCore::new(root.path().into()).await.unwrap();
    let mut settings = core.get_settings().await;
    settings.proxy.mode = "manual".into();
    settings.proxy.http_proxy = Some("not a proxy url".into());
    assert!(core.update_settings(settings).await.is_err());
    assert_eq!(core.get_settings().await.proxy.mode, crate::Settings::default().proxy.mode);
    core.scheduler.stop().await;
}

/// A minimal SOCKS5 proxy (no authentication) that records the requested
/// host and then answers one HTTP request itself.
async fn socks5() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("socks5h://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut head = [0u8; 2];
                socket.read_exact(&mut head).await.unwrap();
                let mut methods = vec![0u8; head[1] as usize];
                socket.read_exact(&mut methods).await.unwrap();
                socket.write_all(&[5, 0]).await.unwrap();
                let mut request = [0u8; 4];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(request[3], 3, "socks5h sends the host name");
                let mut length = [0u8; 1];
                socket.read_exact(&mut length).await.unwrap();
                let mut host = vec![0u8; length[0] as usize];
                socket.read_exact(&mut host).await.unwrap();
                let mut port = [0u8; 2];
                socket.read_exact(&mut port).await.unwrap();
                log.lock().await.push(format!("{}:{}", String::from_utf8_lossy(&host), u16::from_be_bytes(port)));
                socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                let mut buffer = vec![0; 4096];
                let _ = socket.read(&mut buffer).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            });
        }
    });
    (address, seen)
}

#[tokio::test]
async fn socks5_proxies_carry_engine_requests() {
    let (address, seen) = socks5().await;
    let root = tempfile::tempdir().unwrap();
    let core = crate::DlmanCore::new(root.path().into()).await.unwrap();
    let mut settings = core.get_settings().await;
    settings.proxy.mode = "manual".into();
    settings.proxy.http_proxy = Some(address);
    core.update_settings(settings).await.unwrap();
    let client = core.download_manager.scoped_client();
    let body = client.get("http://files.invalid:8080/x").send().await.unwrap().text().await.unwrap();
    assert_eq!(body, "ok");
    assert_eq!(seen.lock().await.as_slice(), ["files.invalid:8080"]);
    core.scheduler.stop().await;
}
