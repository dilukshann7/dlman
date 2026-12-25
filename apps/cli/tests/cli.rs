//! Runs the command against its own data directory and a local server.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

const DEFAULT_QUEUE: &str = "00000000-0000-0000-0000-000000000000";

fn dlman(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dlman"))
        .env("DLMAN_DATA_DIR", root.join("data"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn json(output: Output) -> serde_json::Value {
    serde_json::from_str(&success(output)).unwrap()
}

/// Serves `/<number>.bin` with 64 KiB of that number, and nothing else.
fn server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            std::thread::spawn(move || {
                let mut socket = socket.unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                loop {
                    let mut request = String::new();
                    if reader.read_line(&mut request).unwrap_or(0) == 0 { return }
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 2 { line.clear(); }
                    let name = request.split(['/', '.']).nth(1).and_then(|name| name.parse::<u8>().ok());
                    let (status, body) = match name {
                        Some(number) => ("200 OK", vec![number; 64 * 1024]),
                        None => ("404 Not Found", Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n", body.len());
                    if socket.write_all(head.as_bytes()).is_err() { return }
                    if !request.starts_with("HEAD") && socket.write_all(&body).is_err() { return }
                }
            });
        }
    });
    url
}

#[test]
fn starting_a_queue_stays_until_everything_is_downloaded() {
    let root = tempfile::tempdir().unwrap();
    let server = server();
    success(dlman(root.path(), &["config", "set", "max_concurrent_downloads", "2"]));
    for number in 1..=5 {
        let added = json(dlman(root.path(), &["--output", "json", "add", &format!("{server}/{number}.bin"), "-o", "files"]));
        assert_eq!(added["status"], "queued");
        // Relative folders are saved as seen from where the command ran.
        assert_eq!(Path::new(added["destination"].as_str().unwrap()), std::path::absolute(root.path().join("files")).unwrap());
    }
    let output = success(dlman(root.path(), &["queue", "start", DEFAULT_QUEUE]));
    assert!(output.contains("5 of 5"), "{output}");
    for number in 1..=5u8 {
        assert_eq!(std::fs::read(root.path().join("files").join(format!("{number}.bin"))).unwrap(), vec![number; 64 * 1024]);
    }
    let listed = json(dlman(root.path(), &["--output", "json", "list"]));
    assert!(listed.as_array().unwrap().iter().all(|d| d["status"] == "completed"), "{listed}");
}

#[test]
fn long_names_in_any_script_and_invalid_colors_do_not_crash() {
    let root = tempfile::tempdir().unwrap();
    let name = "%E4%B8%8B%E8%BD%BD".repeat(20);
    success(dlman(root.path(), &["add", &format!("http://127.0.0.1:9/a{name}.zip")]));
    let table = success(dlman(root.path(), &["--output", "table", "list"]));
    assert!(table.contains("a下载") && table.contains("..."), "{table}");

    for color in ["red", "#12", "#ééé", "#12345g"] {
        assert!(!dlman(root.path(), &["queue", "create", "Bad", "--color", color]).status.success(), "{color}");
    }
    success(dlman(root.path(), &["queue", "create", "Good", "--color", "3b82f6"]));
    let queues = json(dlman(root.path(), &["--output", "json", "queue", "list"]));
    assert!(queues.as_array().unwrap().iter().any(|queue| queue["name"] == "Good" && queue["color"] == "#3b82f6"));

    // Files written by other versions are not checked, so listing must cope.
    for queue in std::fs::read_dir(root.path().join("data").join("queues")).unwrap() {
        let path = queue.unwrap().path();
        let changed = std::fs::read_to_string(&path).unwrap().replace("#3b82f6", "é");
        std::fs::write(&path, changed).unwrap();
    }
    assert!(success(dlman(root.path(), &["queue", "list"])).contains("Good"));
}

#[test]
fn output_must_be_a_folder() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("taken.zip"), b"mine").unwrap();
    let result = dlman(root.path(), &["add", "http://127.0.0.1:9/a.zip", "-o", "taken.zip"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("folder"));
}

#[test]
fn secrets_are_only_exported_on_request_and_survive_an_import_without_them() {
    let root = tempfile::tempdir().unwrap();
    let path = |name: &str| root.path().join(name).display().to_string();
    success(dlman(root.path(), &["add", "http://127.0.0.1:9/a.zip"]));
    success(dlman(root.path(), &["export", "--include-secrets", "-o", &path("all.json")]));

    // Give the saved data a session cookie and a proxy login.
    let mut data: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path("all.json")).unwrap()).unwrap();
    data["downloads"][0]["cookies"] = "session=cookie-secret".into();
    data["settings"]["proxy"] = serde_json::json!({
        "mode": "manual", "http_proxy": "http://127.0.0.1:9", "https_proxy": null, "no_proxy": null,
        "username": "me", "password": "proxy-secret",
    });
    std::fs::write(path("all.json"), data.to_string()).unwrap();
    success(dlman(root.path(), &["import", &path("all.json")]));

    let shared = success(dlman(root.path(), &["export"]));
    assert!(shared.contains("a.zip") && !shared.contains("secret"), "{shared}");
    for args in [&["--output", "json", "list"][..], &["--output", "json", "config", "show"]] {
        assert!(!success(dlman(root.path(), args)).contains("secret"));
    }

    std::fs::write(path("shared.json"), shared).unwrap();
    success(dlman(root.path(), &["import", &path("shared.json")]));
    let all = success(dlman(root.path(), &["export", "--include-secrets"]));
    assert!(all.contains("cookie-secret") && all.contains("proxy-secret"), "{all}");
}
