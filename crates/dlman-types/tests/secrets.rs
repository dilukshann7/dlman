use dlman_types::{Download, ProxySettings};

fn proxy(http: &str, username: &str, password: Option<&str>) -> ProxySettings {
    ProxySettings {
        mode: "manual".into(),
        http_proxy: Some(http.into()),
        https_proxy: None,
        no_proxy: None,
        username: Some(username.into()),
        password: password.map(Into::into),
    }
}

#[test]
fn shared_copies_hold_no_cookies_or_proxy_password() {
    let mut download = Download::new("https://example.com/a".into(), "x".into(), uuid::Uuid::nil());
    download.cookies = Some("session=secret".into());
    assert!(!serde_json::to_string(&download.without_secrets()).unwrap().contains("secret"));

    for address in ["http://me:secret@proxy:8080/", "me:secret@proxy:8080", "socks5h://me:se@cret@proxy:1080"] {
        let public = proxy(address, "me", Some("secret")).without_secrets();
        let json = serde_json::to_string(&public).unwrap();
        assert!(!json.contains("secret") && !json.contains("cret@"), "{json}");
        assert!(public.http_proxy.unwrap().contains("proxy:"));
    }
}

#[test]
fn a_proxy_password_is_only_restored_for_the_same_proxy_and_user() {
    let saved = proxy("http://proxy:8080", "me", Some("secret"));
    let mut same = saved.clone().without_secrets();
    same.restore_secrets(&saved);
    assert_eq!(same.password.as_deref(), Some("secret"));

    for other in [proxy("http://elsewhere:8080", "me", None), proxy("http://proxy:8080", "you", None)] {
        let mut other = other;
        other.restore_secrets(&saved);
        assert_eq!(other.password, None);
    }
}
