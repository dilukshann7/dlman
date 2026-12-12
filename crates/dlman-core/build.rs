//! Bake the media tool catalog and verified per-file hashes into the executable.
//!
//! The catalog (pinned archive URLs, sizes and SHA-256 digests for this target)
//! lets the app download the tools on first use instead of shipping them in the
//! installer. The prepared manifest, written by `tools/fetch-media-tools.py` in
//! release builds, adds the digest of every extracted executable.
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

/// Reject the prepared manifest. Release builds (`DLMAN_MEDIA_TOOLS_REQUIRED`)
/// fail; source and CLI builds, which do not ship the tools, continue without
/// them so a stale local preparation cannot block unrelated work.
fn reject(required: bool, message: &str) -> String {
    assert!(!required, "{message}");
    println!("cargo:warning={message}; building without bundled media tools");
    "{}".to_owned()
}

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let manifest = root.join("apps/desktop/src-tauri/resources/media-tools/manifest.json");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!(
        "cargo:rerun-if-changed={}",
        root.join("tools/media-tools.lock.json").display()
    );
    // Source-only/CLI builds need no tools. A desktop release prepares this file first.
    let required = env::var_os("DLMAN_MEDIA_TOOLS_REQUIRED").is_some();
    println!("cargo:rerun-if-env-changed=DLMAN_MEDIA_TOOLS_REQUIRED");
    let contents = match fs::read_to_string(&manifest) {
        Ok(contents) => {
            let value: serde_json::Value =
                serde_json::from_str(&contents).expect("Invalid prepared media manifest");
            let lock_bytes = fs::read(root.join("tools/media-tools.lock.json"))
                .expect("Media tool lock missing");
            let lock: serde_json::Value =
                serde_json::from_slice(&lock_bytes).expect("Invalid media tool lock");
            let platform = value["platform"].as_str().expect("Missing media platform");
            let target = env::var("TARGET").unwrap();
            let tools = &lock["targets"][platform];
            let expected = format!("{:x}", Sha256::digest(&lock_bytes));
            let archives: Vec<_> = tools["tools"]
                .as_array()
                .map(|tools| tools.iter().map(|entry| entry["sha256"].clone()).collect())
                .unwrap_or_default();
            let outputs: usize = tools["tools"]
                .as_array()
                .map(|tools| {
                    tools
                        .iter()
                        .map(|entry| entry["outputs"].as_object().map_or(0, |o| o.len()))
                        .sum()
                })
                .unwrap_or(0);
            if tools["target"].as_str() != Some(target.as_str()) {
                reject(required, "Prepared YouTube tools do not match the release target; run fetch-media-tools.py")
            } else if value["source_lock_sha256"].as_str() != Some(expected.as_str()) {
                reject(required, "Stale media tool manifest; run fetch-media-tools.py")
            } else if value["archives"] != serde_json::Value::Array(archives) {
                reject(required, "Prepared tools differ from pinned archives; run fetch-media-tools.py")
            } else if value["files"].as_object().map(|files| files.len()) != Some(outputs) {
                reject(required, "Prepared tools are incomplete; run fetch-media-tools.py")
            } else {
                contents
            }
        }
        Err(_) => {
            assert!(
                !required,
                "YouTube resources missing; run tools/fetch-media-tools.py before packaging"
            );
            "{}".into()
        }
    };
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out.join("youtube-tools.json"), contents).unwrap();
    fs::write(out.join("media-catalog.json"), catalog(&root)).unwrap();
}

/// This target's entry of the lock, with the lock's digest, or `{}` when the
/// target has no pinned tools.
fn catalog(root: &std::path::Path) -> String {
    let lock_bytes = fs::read(root.join("tools/media-tools.lock.json")).expect("Media tool lock missing");
    let lock: serde_json::Value = serde_json::from_slice(&lock_bytes).expect("Invalid media tool lock");
    let target = env::var("TARGET").unwrap();
    let found = lock["targets"]
        .as_object()
        .and_then(|targets| targets.iter().find(|(_, entry)| entry["target"].as_str() == Some(target.as_str())));
    match found {
        Some((platform, entry)) => serde_json::json!({
            "platform": platform,
            "lock_sha256": format!("{:x}", Sha256::digest(&lock_bytes)),
            "tools": entry["tools"],
        })
        .to_string(),
        None => "{}".into(),
    }
}
