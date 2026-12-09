use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn verify(file: &Path, data_dir: &Path, expected: Option<&str>, json: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dlman"));
    cmd.env("DLMAN_DATA_DIR", data_dir);
    if json {
        cmd.args(["--output", "json"]);
    }
    cmd.arg("verify").arg(file);
    if let Some(expected) = expected {
        cmd.arg("--sha256").arg(expected);
    }
    let result = cmd.output().unwrap();
    assert!(
        !data_dir.exists(),
        "offline verification initialized app state"
    );
    result
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn failure(output: Output, message: &str) {
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "failures must not look like successful digests"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn prints_known_hash_for_empty_and_multichunk_binary_files() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file with spaces.bin");
    let data_dir = dir.path().join("unused-state");
    fs::write(&file, []).unwrap();
    assert_eq!(success(verify(&file, &data_dir, None, false)), EMPTY);
    let bytes: Vec<u8> = (0..=255u8).cycle().take(256 * 1024).collect();
    fs::write(&file, bytes).unwrap();
    assert_eq!(
        success(verify(&file, &data_dir, None, false)),
        "2312394bd99545d9de131c24efb781e765ac1aec243f2ed9347597a793a415e9"
    );
}

#[test]
fn accepts_uppercase_and_supports_json() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample");
    fs::write(&file, b"abc").unwrap();
    let text = success(verify(
        &file,
        &dir.path().join("unused"),
        Some(&ABC.to_uppercase()),
        true,
    ));
    let result: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["sha256"], ABC);
}

#[test]
fn rejects_mismatch_and_invalid_hex() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample");
    let data_dir = dir.path().join("unused");
    fs::write(&file, b"abc").unwrap();
    failure(verify(&file, &data_dir, Some(EMPTY), false), "mismatch");
    for invalid in ["a".repeat(63), "z".repeat(64)] {
        failure(
            verify(&file, &data_dir, Some(&invalid), false),
            "64 hexadecimal",
        );
    }
}

#[test]
fn rejects_directories_and_missing_files() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("unused");
    failure(verify(dir.path(), &data_dir, None, false), "regular file");
    failure(
        verify(&dir.path().join("not-here"), &data_dir, None, false),
        "not-here",
    );
}
