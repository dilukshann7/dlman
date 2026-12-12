use dlman_types::Settings;

#[test]
fn new_profiles_enable_startup_by_default() {
    assert!(Settings::default().start_on_boot);
}

#[test]
fn older_payloads_without_a_startup_preference_use_the_enabled_default() {
    let mut payload = serde_json::to_value(Settings::default()).unwrap();
    payload.as_object_mut().unwrap().remove("start_on_boot");
    let settings: Settings = serde_json::from_value(payload).unwrap();
    assert!(settings.start_on_boot);
}

#[test]
fn an_explicit_opt_out_survives_a_settings_round_trip() {
    let settings = Settings {
        start_on_boot: false,
        ..Default::default()
    };
    let saved = serde_json::to_string(&settings).unwrap();
    let loaded: Settings = serde_json::from_str(&saved).unwrap();
    assert!(!loaded.start_on_boot);
}

#[test]
fn preferences_are_flat_and_default_to_enabled_for_older_payloads() {
    let mut payload = serde_json::to_value(Settings::default()).unwrap();
    let object = payload.as_object_mut().unwrap();
    assert_eq!(object["notify_on_complete"], true, "preferences serialize as flat fields");
    for key in ["notify_on_complete", "notify_on_error", "auto_check_updates", "toast_show_info"] {
        object.remove(key);
    }
    let settings: Settings = serde_json::from_value(payload).unwrap();
    assert!(settings.preferences.notify_on_complete);
    assert!(settings.preferences.notify_on_error);
    assert!(settings.preferences.auto_check_updates);
    assert!(settings.preferences.toast_show_info);
}

#[test]
fn an_update_check_opt_out_survives_a_round_trip() {
    let mut settings = Settings::default();
    settings.preferences.auto_check_updates = false;
    settings.preferences.notify_sound = false;
    let loaded: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
    assert_eq!(loaded.preferences, settings.preferences);
}

#[test]
fn connections_per_download_are_clamped() {
    let mut settings = Settings::default();
    assert_eq!(settings.connections_per_download(), 8);
    settings.default_segments = 0;
    assert_eq!(settings.connections_per_download(), 1);
    settings.default_segments = 500;
    assert_eq!(settings.connections_per_download(), dlman_types::MAX_CONNECTIONS_PER_DOWNLOAD);
}
