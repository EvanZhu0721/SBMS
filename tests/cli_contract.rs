use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "sbms-cli-contract-{}-{}-{name}",
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn config_path(&self) -> PathBuf {
        self.0.join("SBMS").join("config-v2.json")
    }

    fn profiles_path(&self) -> PathBuf {
        self.0.join("SBMS").join("config-profiles-v1.json")
    }

    fn overrides_path(&self) -> PathBuf {
        self.0.join("SBMS").join("display-overrides-v1.json")
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(root: &TestRoot, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbms"))
        .args(arguments)
        .env("LOCALAPPDATA", root.path())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

fn usage() -> &'static str {
    "usage:
  sbms --version
  sbms list
  sbms scale list
  sbms scale set <percent>
  sbms gpus
  sbms start
  sbms stop
  sbms map [--target <monitor-device-path>] [--hold-ms <milliseconds>]
  sbms plan validate <plan.json>
  sbms plan run <plan.json> [--hold-ms <milliseconds>]
  sbms config path|list|show [<profile>]
  sbms config save <profile>
  sbms config import <profile> <file.json> [--replace] [--activate]
  sbms config export <profile> <file.json> [--force]
  sbms config activate|delete <profile>
  sbms config reload
  sbms config auto-map [<on|off>]
  sbms config set-size <monitor-device-path> <diagonal-inches> [<width>:<height>]
  sbms config clear-size <monitor-device-path>
  sbms config set-target <monitor-device-path>|clear-target|reset
  sbms shutdown
  sbms ui
"
}

#[test]
fn cli_version_and_usage_have_stable_output_and_exit_codes() {
    let root = TestRoot::new("version");
    let output = run(&root, &["--version"]);

    assert!(output.status.success());
    assert_eq!(
        text(&output.stdout),
        format!("sbms {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(text(&output.stderr), "");

    for arguments in [
        &[][..],
        &["unknown"],
        &["--version", "extra"],
        &["start", "extra"],
        &["stop", "extra"],
    ] {
        let root = TestRoot::new("usage");
        let output = run(&root, arguments);

        assert_eq!(output.status.code(), Some(2));
        assert_eq!(text(&output.stdout), "");
        assert_eq!(text(&output.stderr), usage());
    }
}

#[test]
fn config_path_and_missing_config_show_initializes_default_profile() {
    let root = TestRoot::new("config-defaults");
    let path_output = run(&root, &["config", "path"]);

    assert!(path_output.status.success());
    assert_eq!(
        text(&path_output.stdout).trim_end(),
        root.profiles_path().display().to_string()
    );

    let show_output = run(&root, &["config", "show"]);
    assert!(show_output.status.success());
    let shown: Value = serde_json::from_slice(&show_output.stdout).unwrap();
    assert_eq!(shown["version"], 2);
    assert_eq!(shown["groups"].as_array().unwrap().len(), 1);
    assert_eq!(shown["groups"][0]["id"], 0);
    assert_eq!(shown["selected_group_id"], 0);
    assert!(root.profiles_path().exists());
    assert!(!root.config_path().exists());
}

#[test]
fn clear_target_changes_only_the_first_output_and_preserves_invalid_input() {
    let root = TestRoot::new("clear-target");
    let config_path = root.config_path();
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    let original = json!({
        "version": 2,
        "groups": [
            {
                "id": 3,
                "route": {
                    "kind": "mirror",
                    "target_id": "stable-display-id"
                }
            },
            {
                "id": 5,
                "route": {
                    "kind": "stream_only",
                    "screen": {
                        "width": 1920,
                        "height": 1080,
                        "refresh_millihz": 60000,
                        "aspect_ratio": {"width": 16, "height": 9},
                        "rotation": "deg0"
                    }
                }
            },
            {
                "id": 7,
                "route": {
                    "kind": "mirror"
                }
            }
        ],
        "selected_group_id": 3
    });
    fs::write(&config_path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();

    let output = run(&root, &["config", "clear-target"]);

    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(text(&output.stdout).starts_with("saved=default revision=2 reload="));
    let profiles: Value = serde_json::from_slice(&fs::read(root.profiles_path()).unwrap()).unwrap();
    let saved = &profiles["profiles"][0]["config"];
    assert_eq!(saved["groups"][0]["id"], 3);
    assert_eq!(saved["groups"][0]["route"], json!({"kind": "mirror"}));
    assert_eq!(saved["groups"][1], original["groups"][1]);
    assert_eq!(saved["groups"][2], original["groups"][2]);
    assert_eq!(saved["selected_group_id"], 3);

    let root = TestRoot::new("bad-config");
    let config_path = root.config_path();
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    let original = b"{not json";
    fs::write(&config_path, original).unwrap();

    let output = run(&root, &["config", "clear-target"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("cannot initialize config profiles"));
    assert_eq!(fs::read(config_path).unwrap(), original);

    let reset = run(&root, &["config", "reset"]);
    assert!(reset.status.success(), "{}", text(&reset.stderr));
    assert!(text(&reset.stdout).starts_with("reset=default revision=2 reload="));
    assert_eq!(fs::read(root.config_path()).unwrap(), original);
    let shown = run(&root, &["config", "show"]);
    let config: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(config["version"], 2);
    assert_eq!(config["groups"].as_array().unwrap().len(), 1);
}

#[test]
fn config_profiles_import_activate_export_and_enforce_limit() {
    let root = TestRoot::new("profiles");
    let imported_path = root.path().join("Gaming 配置.json");
    let imported = json!({
        "version": 2,
        "groups": [{
            "id": 0,
            "route": {"kind": "mirror", "target_id": "gaming-display"}
        }],
        "selected_group_id": 0
    });
    fs::write(
        &imported_path,
        serde_json::to_vec_pretty(&imported).unwrap(),
    )
    .unwrap();

    let imported_output = run(
        &root,
        &[
            "config",
            "import",
            "gaming",
            imported_path.to_str().unwrap(),
            "--activate",
        ],
    );
    assert!(
        imported_output.status.success(),
        "{}",
        text(&imported_output.stderr)
    );
    assert!(text(&imported_output.stdout).contains("imported=gaming"));

    let shown = run(&root, &["config", "show"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&shown.stdout).unwrap(),
        imported
    );

    let exported_path = root.path().join("exported.json");
    let exported = run(
        &root,
        &[
            "config",
            "export",
            "gaming",
            exported_path.to_str().unwrap(),
        ],
    );
    assert!(exported.status.success(), "{}", text(&exported.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(exported_path).unwrap()).unwrap(),
        imported
    );

    assert!(run(&root, &["config", "save", "third"]).status.success());
    let fourth = run(&root, &["config", "save", "fourth"]);
    assert_eq!(fourth.status.code(), Some(1));
    assert!(text(&fourth.stderr).contains("3-profile limit"));

    let listed = run(&root, &["config", "list"]);
    let profiles: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(profiles.as_array().unwrap().len(), 3);
    assert!(
        profiles
            .as_array()
            .unwrap()
            .iter()
            .any(|profile| { profile["id"] == "gaming" && profile["active"] == true })
    );
}

#[test]
fn config_export_never_overwrites_store_or_existing_destination_without_force() {
    let root = TestRoot::new("safe-export");
    let initialized = run(&root, &["config", "show"]);
    assert!(initialized.status.success());
    let store_bytes = fs::read(root.profiles_path()).unwrap();

    let self_export = run(
        &root,
        &[
            "config",
            "export",
            "default",
            root.profiles_path().to_str().unwrap(),
            "--force",
        ],
    );
    assert_eq!(self_export.status.code(), Some(1));
    assert!(text(&self_export.stderr).contains("config profile store"));
    assert_eq!(fs::read(root.profiles_path()).unwrap(), store_bytes);

    let destination = root.path().join("existing.json");
    fs::write(&destination, b"keep-me").unwrap();
    let refused = run(
        &root,
        &["config", "export", "default", destination.to_str().unwrap()],
    );
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(fs::read(destination).unwrap(), b"keep-me");
}

#[test]
fn plan_validation_reports_valid_and_empty_plans() {
    let root = TestRoot::new("plan");
    let valid_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("portrait-stream.json");
    let valid = run(&root, &["plan", "validate", valid_path.to_str().unwrap()]);

    assert!(valid.status.success(), "{}", text(&valid.stderr));
    assert_eq!(text(&valid.stdout), "valid_groups=1\n");

    let empty_path = root.path().join("empty-plan.json");
    fs::write(&empty_path, br#"{"groups":[]}"#).unwrap();
    let empty = run(&root, &["plan", "validate", empty_path.to_str().unwrap()]);

    assert_eq!(empty.status.code(), Some(1));
    assert!(text(&empty.stderr).contains("at least one mapping group is required"));
}

#[test]
fn config_auto_map_and_display_size_overrides_persist_and_preserve_corrupt_files() {
    let root = TestRoot::new("auto-map-and-size");

    let initial = run(&root, &["config", "auto-map"]);
    assert!(initial.status.success(), "{}", text(&initial.stderr));
    assert_eq!(text(&initial.stdout), "auto_map_on_login=false\n");

    let enabled = run(&root, &["config", "auto-map", "on"]);
    assert!(enabled.status.success(), "{}", text(&enabled.stderr));
    assert!(text(&enabled.stdout).starts_with("auto_map_on_login=true reload="));
    assert_eq!(
        text(&run(&root, &["config", "auto-map"]).stdout),
        "auto_map_on_login=true\n"
    );

    let disabled = run(&root, &["config", "auto-map", "off"]);
    assert!(disabled.status.success(), "{}", text(&disabled.stderr));
    assert!(text(&disabled.stdout).starts_with("auto_map_on_login=false reload="));

    let bad_flag = run(&root, &["config", "auto-map", "maybe"]);
    assert_eq!(bad_flag.status.code(), Some(2));
    assert_eq!(text(&bad_flag.stderr), usage());

    let set_a = run(&root, &["config", "set-size", "display-a", "27", "16:9"]);
    assert!(set_a.status.success(), "{}", text(&set_a.stderr));
    assert!(text(&set_a.stdout).starts_with("display_size=display-a inches=27 reload="));

    let set_b = run(&root, &["config", "set-size", "display-b", "15.6"]);
    assert!(set_b.status.success(), "{}", text(&set_b.stderr));

    let overrides: Value =
        serde_json::from_slice(&fs::read(root.overrides_path()).unwrap()).unwrap();
    assert_eq!(overrides["version"], 1);
    assert_eq!(overrides["displays"].as_array().unwrap().len(), 2);
    assert_eq!(overrides["displays"][0]["display_id"], "display-a");
    assert_eq!(overrides["displays"][0]["diagonal_inches"], 27.0);
    assert_eq!(
        overrides["displays"][0]["aspect_ratio"],
        json!({"width": 16, "height": 9})
    );
    assert_eq!(overrides["displays"][1]["display_id"], "display-b");
    assert_eq!(overrides["displays"][1]["diagonal_inches"], 15.6);

    let invalid_ratio = run(&root, &["config", "set-size", "display-a", "27", "16:0"]);
    assert_eq!(invalid_ratio.status.code(), Some(1));

    let cleared = run(&root, &["config", "clear-size", "display-a"]);
    assert!(cleared.status.success(), "{}", text(&cleared.stderr));
    assert!(text(&cleared.stdout).starts_with("cleared_size=display-a removed=true reload="));

    let cleared_again = run(&root, &["config", "clear-size", "display-a"]);
    assert!(cleared_again.status.success());
    assert!(
        text(&cleared_again.stdout).starts_with("cleared_size=display-a removed=false reload=")
    );

    let corrupt_root = TestRoot::new("corrupt-overrides");
    fs::create_dir_all(corrupt_root.overrides_path().parent().unwrap()).unwrap();
    let corrupt_bytes = b"{not-valid-json";
    fs::write(corrupt_root.overrides_path(), corrupt_bytes).unwrap();

    let refused = run(&corrupt_root, &["config", "set-size", "display-a", "24"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(text(&refused.stderr).contains("cannot update display overrides"));
    assert_eq!(
        fs::read(corrupt_root.overrides_path()).unwrap(),
        corrupt_bytes
    );
}
