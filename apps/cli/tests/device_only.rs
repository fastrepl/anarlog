#![cfg(all(debug_assertions, not(target_os = "macos")))]

use std::{path::Path, process::Command};

const SHARE: &str = "//server.invalid/share/file";

fn run(machine: &Path, args: &[&str], auth_path: Option<&str>) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anarlog"));
    for name in ["ANARLOG_BASE", "ANARLOG_DB_PATH", "ANARLOG_AUTH_PATH"] {
        command.env_remove(name);
    }
    if let Some(path) = auth_path {
        command.env("ANARLOG_AUTH_PATH", path);
    }
    let output = command
        .env("ANARLOG_MACHINE_DIR", machine)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
}

#[test]
fn explicit_paths_stay_on_a_device_only_computer() {
    let machine = tempfile::tempdir().unwrap();
    std::fs::write(
        machine.path().join("managed_settings.json"),
        r#"{"schema_version":1,"settings":{"network_access":"device_only"}}"#,
    )
    .unwrap();
    let local = tempfile::tempdir().unwrap();
    let base = local.path().to_str().unwrap();
    let content = local.path().join("content.md");
    let proposal = |file| {
        [
            "--base",
            base,
            "proposals",
            "create",
            "--meeting",
            "m",
            "--kind",
            "memo",
            "--content-file",
            file,
        ]
    };

    for args in [
        &["--base", SHARE, "meetings", "list"][..],
        &["--db-path", SHARE, "meetings", "list"],
        &["--db-path", SHARE, "mcp"],
        &proposal(SHARE),
    ] {
        let output = run(machine.path(), args, None);
        assert!(output.contains("own drives"), "{args:?}: {output}");
    }
    assert!(run(machine.path(), &["auth", "status"], Some(SHARE)).contains("own drives"));

    let doctor = run(machine.path(), &["--db-path", SHARE, "doctor"], None);
    assert!(doctor.contains("own drives"), "{doctor}");
    assert!(doctor.contains(r#""effective": "device_only""#), "{doctor}");

    for args in [
        &["--base", base, "meetings", "list"][..],
        &proposal(content.to_str().unwrap()),
    ] {
        let output = run(machine.path(), args, None);
        assert!(output.contains("database_not_found"), "{args:?}: {output}");
    }
}
