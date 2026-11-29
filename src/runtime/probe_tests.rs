use super::*;
use std::{os::unix::fs::PermissionsExt, process::Command};

#[test]
fn registration_recovers_owned_probes_before_cache_reuse() -> Result<()> {
    if std::env::var_os("AN_PROBE_TEST_CHILD").is_some() {
        return exercise_registration();
    }
    let dir = std::env::temp_dir().join(uid());
    fs::create_dir(&dir)?;
    let executable = dir.join("container");
    fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
cd "$AN_HOME"
echo "$*" >> calls
case "$1" in
    image) cat image.json ;;
    list) cat inventory ;;
    run) echo "keepalive failed" >&2; exit 1 ;;
    *) exit 2 ;;
esac
"#,
    )?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "runtime::probe_tests::registration_recovers_owned_probes_before_cache_reuse",
        ])
        .env("AN_HOME", &dir)
        .env("AN_TEST_CONTAINER", executable)
        .env("AN_PROBE_TEST_CHILD", "1")
        .output()?;
    fs::remove_dir_all(dir)?;
    ensure!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    Ok(())
}

fn exercise_registration() -> Result<()> {
    let dir = root()?;
    let mut db = connect()?;
    let key = "a".repeat(64);
    let digest = format!("sha256:{key}");
    let image = format!("example@{digest}");
    let platform = json!({"os":"linux","architecture":"arm64","variant":"v8"});
    fs::write(
        dir.join("image.json"),
        json!([{"configuration":{"name":image,"descriptor":{"digest":digest}},
        "variants":[{"platform":platform,"digest":"variant"}]}])
        .to_string(),
    )?;
    fs::write(dir.join("inventory"), "[]")?;
    let err = register(&mut db, &image).unwrap_err();
    assert!(err.to_string().contains("keepalive failed"));
    let calls = fs::read_to_string(dir.join("calls"))?;
    let run = calls.lines().find(|line| line.starts_with("run ")).unwrap();
    assert!(run.contains("--platform linux/arm64/v8 "));
    assert!(run.contains("--entrypoint /bin/sleep "));
    assert!(run.ends_with(" infinity"));
    assert_eq!(get(&db, "admission_failure", &image)?["stage"], "startup");
    assert!(find(&db, "probe", &key)?.is_none());
    assert!(find(&db, "image", &image)?.is_none());

    put(
        &db,
        "admission",
        &digest,
        &json!({"spec":"spool/v2","manifest":{"name":"example"},
        "manifest_digest":"digest","variant":"variant","platform":platform,"code_revision":"revision"}),
    )?;
    put(
        &db,
        "probe",
        &key,
        &json!({"stage":"cleanup","name":"pending"}),
    )?;
    fs::write(dir.join("calls"), "")?;
    fs::write(
        dir.join("inventory"),
        r#"[{"id":"pending","configuration":{"labels":{}}}]"#,
    )?;
    assert!(register(&mut db, &image)
        .unwrap_err()
        .to_string()
        .contains("Probe identity mismatch"));
    assert!(find(&db, "probe", &key)?.is_some());
    fs::write(dir.join("inventory"), "[]")?;
    assert_eq!(register(&mut db, &image)?, image);
    assert!(find(&db, "probe", &key)?.is_none());
    let calls = fs::read_to_string(dir.join("calls"))?;
    assert!(!calls
        .lines()
        .any(|line| line.starts_with("run ") || line.starts_with("delete ")));
    Ok(())
}
