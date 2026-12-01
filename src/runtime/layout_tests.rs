use super::layout::{parse as layout, Layout};
use serde_json::json;
use tar::{Builder, EntryType, Header};

const MANIFEST: &[u8] =
    b"schema: an.spool/v1\nname: example\nsummary: Example\ninputs: []\noutputs: []\n";

fn inspect(replace: &str, entry: Option<(EntryType, &[u8])>) -> anyhow::Result<Layout> {
    let mut archive = Builder::new(Vec::new());
    for (path, kind, data) in [
        ("spool", EntryType::Directory, b"".as_slice()),
        ("spool/code", EntryType::Directory, b""),
        ("spool/SKILL.md", EntryType::Regular, b"Run main"),
        ("spool/spool.yaml", EntryType::Regular, MANIFEST),
        ("spool/code/main", EntryType::Regular, b"x"),
    ] {
        let Some((kind, data)) = (if path == replace {
            entry
        } else {
            Some((kind, data))
        }) else {
            continue;
        };
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(0o755);
        header.set_size(data.len() as u64);
        if kind.is_symlink() {
            header.set_link_name("elsewhere")?;
        }
        archive.append_data(&mut header, path, data)?;
    }
    layout(archive.into_inner()?.as_slice())
}

#[test]
fn admission_requires_real_files_and_directories() {
    assert_eq!(inspect("", None).unwrap().metadata["skill"], "Run main");
    for path in [
        "spool",
        "spool/code",
        "spool/code/main",
        "spool/SKILL.md",
        "spool/spool.yaml",
    ] {
        assert!(inspect(path, None).is_err(), "{path}");
        assert!(
            inspect(path, Some((EntryType::Symlink, b""))).is_err(),
            "{path}"
        );
    }
    for (path, data) in [
        ("spool/code/main", Vec::new()),
        ("spool/SKILL.md", vec![b' '; 2]),
        ("spool/SKILL.md", vec![0xff]),
        ("spool/SKILL.md", vec![b'x'; 262145]),
        ("spool/spool.yaml", vec![b'x'; 65537]),
    ] {
        assert!(
            inspect(path, Some((EntryType::Regular, &data))).is_err(),
            "{path}"
        );
    }
}

#[test]
fn rejects_archives_exceeding_member_or_total_path_limits() -> anyhow::Result<()> {
    for (count, suffix_len) in [(16385, 0), (4200, 1024)] {
        let mut archive = Builder::new(Vec::new());
        let suffix = "x".repeat(suffix_len);
        for index in 0..count {
            let mut header = Header::new_gnu();
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            archive.append_data(&mut header, format!("spool/{index}{suffix}"), &[][..])?;
        }
        assert_eq!(
            layout(archive.into_inner()?.as_slice())
                .unwrap_err()
                .to_string(),
            "Spool layout exceeds budget"
        );
    }
    Ok(())
}

#[test]
fn preserves_admission_digests_and_omitted_files() -> anyhow::Result<()> {
    let parsed = inspect("", None)?;
    assert_eq!(
        parsed.metadata["manifest_digest"],
        crate::store::hash(MANIFEST)
    );
    assert_eq!(parsed.metadata["code_omissions"], json!([]));
    assert_eq!(
        crate::store::hash(crate::store::canonical(&parsed.code).as_bytes()),
        "7dec80f203ad5a56ddd2a50d648669920a6f261fc40c87ac8693a75370fa7c60"
    );
    let large = vec![0; 1024 * 1024 + 1];
    let parsed = inspect("spool/code/main", Some((EntryType::Regular, &large)))?;
    assert_eq!(
        parsed.metadata["code_omissions"],
        json!(["spool/code/main"])
    );
    assert_eq!(parsed.code, json!({}));
    Ok(())
}

#[test]
fn fixed_operations_require_a_packaged_executable() {
    let manifest = b"schema: an.spool/v3\nname: fixed\nsummary: Test\noperations:\n  run:\n    summary: Run\n    entrypoint: /spool/code/main\n    inputs: []\n    outputs: []\n    audit: []\n    parameters: []\n";
    assert!(inspect("spool/spool.yaml", Some((EntryType::Regular, manifest))).is_ok());
    let absent = String::from_utf8_lossy(manifest).replace("code/main", "code/missing");
    assert!(inspect(
        "spool/spool.yaml",
        Some((EntryType::Regular, absent.as_bytes()))
    )
    .unwrap_err()
    .to_string()
    .contains("Invalid packaged executable"));
}
