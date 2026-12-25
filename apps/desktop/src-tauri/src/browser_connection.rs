//! The port on which the browser extension reaches the application.
//!
//! The port can change while the application runs, and another program may hold
//! it at any time. A working connection is only given up for another one.

use std::future::Future;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use tauri::async_runtime::JoinHandle;

/// Whether the browser extension can connect, for the settings window.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BrowserServerStatus {
    pub running: bool,
    /// The port in use, or the one that should be.
    pub port: u16,
    /// Why the wanted port is not in use.
    pub error: Option<String>,
}

#[derive(Default)]
pub struct BrowserConnection {
    serving: Mutex<Option<(u16, JoinHandle<()>)>>,
    error: Mutex<Option<String>>,
    /// Held while the port changes, together with the setting that holds it.
    pub changing: tokio::sync::Mutex<()>,
}

impl BrowserConnection {
    /// The port in use, if any.
    pub fn port(&self) -> Option<u16> {
        let serving = self.serving.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        serving.as_ref().filter(|(_, task)| !task.inner().is_finished()).map(|(port, _)| *port)
    }

    pub fn status(&self, wanted: u16) -> BrowserServerStatus {
        let port = self.port();
        let error = self.error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        BrowserServerStatus {
            running: port.is_some(),
            port: port.unwrap_or(wanted),
            error: error.filter(|_| port != Some(wanted)),
        }
    }

    /// Serve on `port` from now on. If it is not available, the current
    /// connection stays as it is.
    pub async fn listen_on<S>(&self, port: u16, serve: impl FnOnce(u16) -> S) -> Result<(), String>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        if self.port() == Some(port) {
            return Ok(());
        }
        // Serving never returns, so find out first whether it can start.
        let result = match port {
            0 => Err("Choose a port between 1 and 65535 for the browser extension.".to_string()),
            _ => tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.map(drop).map_err(|error| {
                format!("The browser extension cannot connect on port {port}, because another program may be using it. Choose another port. ({error})")
            }),
        };
        *self.error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = result.clone().err();
        result?;
        let task = tauri::async_runtime::spawn(serve(port));
        let previous = self.serving.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).replace((port, task));
        if let Some((_, previous)) = previous {
            previous.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    /// Accepts connections until it is aborted, like the real server.
    async fn serve(port: u16) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        while listener.accept().await.is_ok() {}
    }

    async fn reachable(port: u16) -> bool {
        for _ in 0..100 {
            if TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.is_ok() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    }

    async fn free_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn a_port_change_keeps_the_old_connection_until_the_new_one_works() {
        tauri::async_runtime::block_on(async {
            let connection = BrowserConnection::default();
            let first = free_port().await;
            connection.listen_on(first, serve).await.unwrap();
            assert!(reachable(first).await);

            let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let busy = taken.local_addr().unwrap().port();
            let error = connection.listen_on(busy, serve).await.unwrap_err();
            assert!(error.contains(&busy.to_string()));
            assert_eq!(connection.port(), Some(first), "a port that is taken changes nothing");
            assert!(reachable(first).await);
            let status = connection.status(busy);
            assert!(status.running && status.port == first && status.error.is_some());

            drop(taken);
            connection.listen_on(busy, serve).await.unwrap();
            assert!(reachable(busy).await);
            assert_eq!(connection.status(busy), BrowserServerStatus { running: true, port: busy, error: None });
            // The old port is free again.
            for attempt in 0.. {
                if TcpListener::bind((Ipv4Addr::LOCALHOST, first)).await.is_ok() { break; }
                assert!(attempt < 100, "the old port is still in use");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
    }

    #[test]
    fn a_failed_start_is_reported_and_can_be_repeated() {
        tauri::async_runtime::block_on(async {
            let connection = BrowserConnection::default();
            let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = taken.local_addr().unwrap().port();
            assert!(connection.listen_on(port, serve).await.is_err());
            let status = connection.status(port);
            assert!(!status.running && status.port == port && status.error.is_some());
            drop(taken);
            connection.listen_on(port, serve).await.unwrap();
            assert_eq!(connection.status(port).error, None);
        });
    }
}
