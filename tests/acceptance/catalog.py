"""Selection and validation of the executable capability inventory."""
import re
import tomllib

GROUPS = ("quick", "system", "benchmark", "reliability", "manual", "agent-trial")
TOOLS = {"cargo", "rustc", "rustfmt", "cargo-clippy", "python3", "codex"}


def load(path):
    spec = tomllib.loads(path.read_text())
    if spec.get("schema_version") != 2:
        raise ValueError("Expected capability inventory schema_version 2")
    checks = spec["checks"]
    ids = [check["id"] for check in checks]
    if len(set(ids)) != len(ids):
        raise ValueError("Duplicate check ID")
    for check in checks:
        if not re.fullmatch(r"[a-z0-9-]+", check["id"]) or check["group"] not in GROUPS:
            raise ValueError("Invalid check ID or group")
        if check["group"] == "manual":
            if not check.get("procedure") or "argv" in check:
                raise ValueError("Manual checks require a procedure, not argv")
        elif not isinstance(check.get("argv"), list) or not check["argv"] or not all(isinstance(arg, str) for arg in check["argv"]):
            raise ValueError("Expected nonempty argv")
        for requirement in check["requires"]:
            if requirement not in TOOLS | {"an", "prebuilt-an", "container", "image"} and not requirement.startswith("image:"):
                raise ValueError(f"Unknown prerequisite: {requirement}")
        placeholders = {name for arg in check.get("argv", []) for name in re.findall(r"\{([^{}]+)\}", arg)}
        if placeholders != set(check.get("parameters", [])) or placeholders - {"image"}:
            raise ValueError("Unspecified command parameters")
    capabilities = {item["id"]: item for item in spec["capabilities"]}
    for item in capabilities.values():
        if set(item["checks"]) - set(ids):
            raise ValueError(f"Unknown checks in {item['id']}")
    return checks, capabilities


def select(checks, capabilities, groups, names, capability_ids):
    known = {check["id"] for check in checks}
    if set(names) - known or set(capability_ids) - capabilities.keys():
        raise ValueError("Unknown check or capability")
    requested = set(names)
    for name in capability_ids:
        requested.update(capabilities[name]["checks"])
    if not groups and not names and not capability_ids:
        groups = ["quick"]
    requested.update(check["id"] for check in checks if check["group"] in groups)
    # Fault injection must be named explicitly; a capability is not permission to kill workers.
    dangerous = {check["id"] for check in checks if check["group"] == "reliability"}
    if requested & dangerous - set(names):
        raise ValueError("Select each reliability case explicitly with --check")
    return requested
