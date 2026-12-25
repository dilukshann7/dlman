use dlman_types::{clearable, PostAction, QueueOptions};

#[test]
fn a_run_command_action_from_the_queue_dialog_is_accepted_and_round_trips() {
    let options: QueueOptions = serde_json::from_str(
        r#"{"name":"Night","max_concurrent":2,"post_action":{"run_command":"echo done"}}"#,
    )
    .unwrap();
    assert_eq!(options.name.as_deref(), Some("Night"));
    let action = options.post_action.unwrap();
    assert!(matches!(&action, PostAction::RunCommand(command) if command == "echo done"));
    assert_eq!(serde_json::to_string(&action).unwrap(), r#"{"run_command":"echo done"}"#);
    // Queues saved by older releases.
    let stored: PostAction = serde_json::from_str(r#"{"runcommand":"echo old"}"#).unwrap();
    assert!(matches!(stored, PostAction::RunCommand(command) if command == "echo old"));
    assert_eq!(serde_json::to_string(&PostAction::Shutdown).unwrap(), r#""shutdown""#);
}

#[test]
fn clearable_tells_null_from_an_absent_field() {
    #[derive(serde::Deserialize)]
    struct Updates {
        #[serde(default, deserialize_with = "clearable")]
        limit: Option<Option<u64>>,
    }
    let limit = |json| serde_json::from_str::<Updates>(json).unwrap().limit;
    assert_eq!(limit("{}"), None);
    assert_eq!(limit(r#"{"limit":null}"#), Some(None));
    assert_eq!(limit(r#"{"limit":0}"#), Some(Some(0)));
}
