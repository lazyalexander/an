//! The admitted executable and ordered parameter choices define a fixed operation.
use super::{description, fields, name, ports};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

pub(super) fn filename(value: &Value) -> Result<&str> {
    let file = value.as_str().context("Expected filename")?;
    ensure!(
        file.len() <= 255
            && file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "Invalid filename"
    );
    crate::artifacts::safe(file)
}

pub(super) fn validate(operations: &Value) -> Result<()> {
    let map = operations.as_object().context("Expected operations")?;
    ensure!(!map.is_empty(), "No operations");
    for (id, op) in map {
        name(&Value::from(id.as_str()), "operation")?;
        fields(
            op,
            &[
                "summary",
                "entrypoint",
                "parameters",
                "inputs",
                "outputs",
                "audit",
            ],
            id,
        )?;
        description(&op["summary"], id)?;
        let path = op["entrypoint"]
            .as_str()
            .and_then(|s| s.strip_prefix("/spool/code/"))
            .context("Expected packaged entrypoint")?;
        crate::artifacts::safe(path)?;
        ports(op, true)?;
        let mut files: HashSet<&str> = op["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        for file in op["audit"].as_array().context("Expected audit file list")? {
            ensure!(
                files.insert(filename(file)?),
                "Overlapping audit or output filenames"
            );
        }
        let mut names = HashSet::new();
        for param in op["parameters"]
            .as_array()
            .context("Expected parameter list")?
        {
            fields(param, &["name", "description", "choices"], "parameter")?;
            name(&param["name"], "parameter")?;
            description(&param["description"], "parameter")?;
            ensure!(names.insert(param["name"].as_str()), "Duplicate parameter");
            let choices = param["choices"].as_array().context("Expected choices")?;
            let mut values = HashSet::new();
            ensure!(
                !choices.is_empty()
                    && choices.iter().all(|v| v
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && !s.contains('\0') && values.insert(s))),
                "Invalid parameter choices"
            );
        }
    }
    Ok(())
}

pub(crate) fn fixed(manifest: &Value) -> bool {
    manifest["schema"] == "an.spool/v3"
}

/// Resolve at admission and again at execution, including direct instance runs.
pub(crate) fn resolve<'a>(
    manifest: &'a Value,
    args: &Value,
    editable: bool,
) -> Result<(&'a Value, Vec<String>)> {
    if !fixed(manifest) {
        ensure!(
            args.get("operation").is_none() && args.get("parameters").is_none(),
            "Operation requires v3 spool"
        );
        let argv: Vec<String> = serde_json::from_value(args["argv"].clone())?;
        ensure!(
            argv.first()
                .is_some_and(|s| !s.is_empty() && !s.starts_with('-')),
            "Invalid argv: expected a guest executable"
        );
        return Ok((manifest, argv));
    }
    ensure!(
        !editable
            && args.get("argv").is_none()
            && args.get("entrypoint").is_none()
            && args["input"].is_null(),
        "Fixed operation requires read-only code, named inputs and no argv or entrypoint override"
    );
    let op = manifest["operations"]
        .get(args["operation"].as_str().context("Expected operation")?)
        .context("Unknown operation")?;
    let mut argv = vec![op["entrypoint"]
        .as_str()
        .context("Missing entrypoint")?
        .to_owned()];
    let params = args
        .get("parameters")
        .map(|p| p.as_object().context("Expected named parameters"))
        .transpose()?;
    let declarations = op["parameters"]
        .as_array()
        .context("Missing parameter declarations")?;
    ensure!(
        params.map_or(0, |p| p.len()) == declarations.len(),
        "Unexpected parameter set"
    );
    for param in declarations {
        let value = params
            .and_then(|p| p.get(param["name"].as_str()?))
            .context("Missing parameter")?;
        ensure!(
            param["choices"]
                .as_array()
                .is_some_and(|c| c.contains(value)),
            "Invalid parameter choice"
        );
        argv.push(
            value
                .as_str()
                .context("Expected parameter string")?
                .to_owned(),
        );
    }
    let outputs = args["outputs"]
        .as_array()
        .context("Expected explicit outputs")?;
    let mut seen = HashSet::new();
    for value in outputs {
        ensure!(
            seen.insert(filename(value)?)
                && op["outputs"]
                    .as_array()
                    .is_some_and(|ports| ports.iter().any(|p| p["name"] == *value)),
            "Undeclared or duplicate operation output"
        );
    }
    Ok((op, argv))
}
