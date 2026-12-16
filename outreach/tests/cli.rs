use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

// Isolate the local ledger and run without any provider credentials.
fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_outreach"))
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn draft_and_preview_offline_without_overwriting_edits() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let contacts = json!([{
        "channel": "email", "to": "rae@example.com", "name": "Rae",
        "subject": "Bike maps", "sender": "Jo",
        "detail": "Your bike map helped me cross town.",
        "ask": "Would a printable version help?"
    }]);
    fs::write(home.join("contacts.json"), contacts.to_string()).unwrap();
    let args = ["draft", "contacts.json", "--out", "drafts.json"];
    let result = run(home, &args);
    assert!(result.status.success(), "{result:?}");

    let path = home.join("drafts.json");
    let mut drafts: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(drafts[0]["to"], contacts[0]["to"]);
    assert_eq!(drafts[0]["subject"], contacts[0]["subject"]);
    let body = drafts[0]["body"].as_str().unwrap();
    assert!(body.contains("Rae") && body.contains("bike map"));

    drafts[0]["body"] = json!("Rae, could I share a print layout?\nJo");
    fs::write(&path, drafts.to_string()).unwrap();
    assert!(!run(home, &args).status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), drafts.to_string());
    let preview = run(home, &["send", "drafts.json"]);
    assert!(preview.status.success(), "{preview:?}");
}

#[test]
fn preview_rechecks_the_reply_window_even_for_later_rows() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut drafts = json!([
        {"channel": "email", "to": "rae@example.com", "subject": "Maps", "body": "Hi Rae."},
        {"channel": "instagram", "to": "123456789", "subject": "",
         "last_inbound_unix": now - 60, "body": "Yes, we have print maps."}
    ]);
    let path = home.join("drafts.json");
    let args = ["send", "drafts.json"];
    fs::write(&path, drafts.to_string()).unwrap();
    let preview = run(home, &args);
    assert!(preview.status.success(), "{preview:?}");

    drafts[1]["last_inbound_unix"] = json!(now - 86_401);
    fs::write(path, drafts.to_string()).unwrap();
    assert!(!run(home, &args).status.success());
}

#[test]
fn opt_out_is_checked_before_loading_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let mut draft =
        json!({"channel": "email", "to": "rae@example.com", "subject": "Maps", "body": "Hi Rae."});
    let path = home.join("drafts.json");
    fs::write(&path, json!([draft]).to_string()).unwrap();
    let args = ["send", "drafts.json", "--confirm"];
    // With a clean environment, no provider can be contacted.
    let unconfigured = run(home, &args);
    assert!(!unconfigured.status.success());
    assert!(String::from_utf8_lossy(&unconfigured.stderr).contains("SMTP_FROM"));
    assert!(
        run(home, &["suppress", "email", "Rae@example.com"])
            .status
            .success()
    );
    let skipped = run(home, &args);
    assert!(skipped.status.success());
    assert!(String::from_utf8_lossy(&skipped.stdout).contains("opted out"));

    draft["last_inbound_unix"] = json!(1);
    fs::write(path, json!([draft]).to_string()).unwrap();
    assert!(!run(home, &args).status.success());
}

#[test]
fn rejects_duplicate_addresses_and_zero_limits() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let mut draft =
        json!({"channel":"email","to":"rae@example.org","subject":"Maps","body":"Hello"});
    let path = home.join("drafts.json");
    fs::write(&path, json!([draft]).to_string()).unwrap();
    for option in ["--daily-limit", "--interval-secs"] {
        assert!(
            !run(home, &["send", "drafts.json", option, "0"])
                .status
                .success()
        );
    }
    let first = draft.clone();
    draft["to"] = json!("Rae@example.org");
    fs::write(path, json!([first, draft]).to_string()).unwrap();
    assert!(!run(home, &["send", "drafts.json"]).status.success());
}
