use crate::{manifest, store::hash};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
};
#[derive(Debug)]
pub(super) struct Layout {
    pub metadata: Value,
    pub code: Value,
}
pub(super) fn parse(reader: impl Read) -> Result<Layout> {
    let mut archive = tar::Archive::new(reader);
    let mut paths = HashMap::new();
    let mut total = 0usize;
    let mut result = json!({});
    let mut code = json!({});
    let mut omissions = Vec::new();
    let mut code_bytes = 0;
    for entry in archive.entries()? {
        let mut e = entry?;
        let bytes = e.path_bytes();
        ensure!(bytes.len() <= 4096, "Export path exceeds limit");
        let path = PathBuf::from_iter(
            e.path()?
                .components()
                .filter(|c| *c != std::path::Component::CurDir),
        );
        if !path.starts_with("spool") {
            continue;
        }
        total += bytes.len();
        ensure!(
            paths.len() < 16384 && total <= 4 * 1024 * 1024,
            "Spool layout exceeds budget"
        );
        ensure!(
            !path
                .components()
                .any(|p| p == std::path::Component::ParentDir),
            "Ambiguous spool path"
        );
        let ty = e.header().entry_type();
        let size = e.size();
        ensure!(
            paths
                .insert(path.clone(), (ty, size, e.header().mode().unwrap_or(0)))
                .is_none(),
            "Duplicate spool path"
        );
        if ty.is_file() && path.starts_with("spool/code") {
            let Some(name) = path.to_str() else {
                omissions.push(path.to_string_lossy().into_owned());
                continue;
            };
            // Admission still accepts large binaries. Their immutable image
            // digest remains available when a source preview is omitted.
            if size <= 1024 * 1024 && code_bytes + size <= 8 * 1024 * 1024 {
                let mut bytes = Vec::new();
                e.read_to_end(&mut bytes)?;
                code[name] = json!(STANDARD.encode(bytes));
                code_bytes += size;
            } else {
                omissions.push(name.to_owned());
            }
        }
        if path == Path::new("spool/SKILL.md") {
            ensure!(
                ty.is_file() && size > 0 && size <= 262144,
                "Invalid SKILL.md"
            );
            let mut s = String::new();
            e.read_to_string(&mut s)?;
            ensure!(!s.trim().is_empty(), "Empty SKILL.md");
            result["skill_digest"] = json!(hash(s.as_bytes()));
            result["skill"] = json!(s);
        }
        if path == Path::new("spool/spool.yaml") {
            ensure!(
                ty.is_file() && size <= manifest::LIMIT,
                "Invalid spool.yaml"
            );
            let mut buf = vec![];
            e.read_to_end(&mut buf)?;
            result["manifest"] = manifest::parse(&buf)?;
            result["manifest_digest"] = json!(hash(&buf));
        }
    }
    ensure!(
        result["manifest"].is_object(),
        "Missing /spool/spool.yaml: add the manifest and rebuild the image"
    );
    ensure!(
        result["skill"].is_string()
            && paths
                .iter()
                .any(|(p, (ty, size, _))| p.starts_with("spool/code")
                    && p.components().count() > 2
                    && ty.is_file()
                    && *size > 0
                    && p.ancestors()
                        .skip(1)
                        .filter(|p| !p.as_os_str().is_empty())
                        .all(|p| paths.get(p).is_some_and(|(t, _, _)| t.is_dir()))),
        "Invalid spool layout"
    );
    for op in result["manifest"]["operations"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
    {
        let path = Path::new(op["entrypoint"].as_str().context("Missing entrypoint")?)
            .strip_prefix("/")?;
        ensure!(
            paths
                .get(path)
                .is_some_and(|(ty, size, mode)| ty.is_file() && *size > 0 && mode & 0o111 != 0)
                && path
                    .ancestors()
                    .skip(1)
                    .filter(|p| !p.as_os_str().is_empty())
                    .all(|p| paths.get(p).is_some_and(|(ty, _, _)| ty.is_dir())),
            "Invalid packaged executable: {}",
            path.display()
        );
    }
    for (id, panel) in result["manifest"]["panels"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if let Some(path) = panel["html"].as_str() {
            let file = Path::new(path);
            ensure!(
                file.ancestors()
                    .skip(1)
                    .filter(|p| !p.as_os_str().is_empty())
                    .all(|p| paths.get(p).is_some_and(|(ty, _, _)| ty.is_dir())),
                "Invalid panel directory: {id}"
            );
            let bytes = crate::artifacts::bytes(&code[path])
                .with_context(|| format!("Missing or oversized panel HTML: {id}"))?;
            ensure!(
                !std::str::from_utf8(&bytes)?.trim().is_empty(),
                "Empty panel HTML: {id}"
            );
        }
    }
    result["code_omissions"] = json!(omissions);
    Ok(Layout {
        metadata: result,
        code,
    })
}
