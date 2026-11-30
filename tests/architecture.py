"""Check declared boundaries; text checks are conservative, not a Rust/SQL parser."""

import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
FIELDS = {
    "domain": {"source": str, "dependencies": list, "negative_fixture": str},
    "provenance": {"entries": dict, "callers": list, "adapter_api": list, "storage_prefix": str},
    "core": {"root": str, "excluded_sources": list},
    "workspace_inbox": {"sources": list, "private_tables": list, "negative_fixture": str},
    "retention": {"consumer": str},
    "grant_storage": {"sources": list, "adapter": str, "storage_kind": str, "negative_fixture": str},
}


class ContractError(ValueError):
    """A malformed contract or a boundary violation."""


def verify(condition, message):
    if not condition:
        raise ContractError(message)


def path_in(root, name, directory=False):
    path = Path(name)
    verify(not path.is_absolute() and path.as_posix() == name
           and name not in ("", ".") and ".." not in path.parts,
           f"Invalid repository-relative path: {name}")
    resolved = (root / path).resolve()
    verify(resolved.is_relative_to(root.resolve()), f"Path escapes repository: {name}")
    verify(resolved.is_dir() if directory else resolved.is_file(), f"Missing path: {name}")
    return resolved


def validate(spec, root=ROOT):
    verify(isinstance(spec, dict) and set(spec) == set(FIELDS), "Unexpected or missing architecture sections")
    for section, fields in FIELDS.items():
        table = spec[section]
        verify(isinstance(table, dict) and set(table) == set(fields), f"{section}: unexpected or missing fields")
        for key, kind in fields.items():
            value = table[key]
            verify(type(value) is kind and bool(value), f"{section}.{key}: expected nonempty {kind.__name__}")
            if kind is list:
                verify(all(isinstance(v, str) and v.strip() for v in value), f"{section}.{key}: expected strings")
                verify(len(value) == len(set(value)), f"{section}.{key}: duplicate entries")
            elif kind is str:
                verify(bool(value.strip()), f"{section}.{key}: empty value")
            else:
                verify(all(isinstance(k, str) and isinstance(v, str) and k and v
                           for k, v in value.items()), f"{section}.{key}: expected string mapping")
    core = path_in(root, spec["core"]["root"], directory=True)
    excluded = [path_in(root, p, directory=True) for p in spec["core"]["excluded_sources"]]
    verify(all(not (p.is_relative_to(core) or core.is_relative_to(p)) for p in excluded),
           "core: excluded sources overlap the core")
    sources = [spec["domain"]["source"], spec["retention"]["consumer"], spec["grant_storage"]["adapter"],
               *spec["provenance"]["callers"], *spec["workspace_inbox"]["sources"], *spec["grant_storage"]["sources"]]
    for name in sources:
        verify(path_in(root, name).is_relative_to(core), f"Source outside core: {name}")
    for section in ("domain", "workspace_inbox", "grant_storage"):
        name = spec[section]["negative_fixture"]
        verify(not path_in(root, name).is_relative_to(core), f"Negative fixture inside core: {name}")
    api = spec["provenance"]
    verify(set(api["entries"]) == set(api["callers"]), "provenance: entries must match callers")
    verify(set(api["entries"].values()) <= set(api["adapter_api"]), "provenance: entry missing from adapter_api")
    verify(all(re.fullmatch(r"\w+(?:::\w+)*", v) for v in api["adapter_api"]), "Invalid adapter API name")
    for name in [api["storage_prefix"], spec["grant_storage"]["storage_kind"], *spec["workspace_inbox"]["private_tables"]]:
        verify(re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", name), f"Invalid storage identifier: {name}")
    verify(spec["grant_storage"]["adapter"] not in spec["grant_storage"]["sources"], "Grant adapter cannot be a restricted reader")
    package = tomllib.loads((root / "Cargo.toml").read_text())
    verify(set(spec["domain"]["dependencies"]) <= set(package.get("dependencies", {})),
           "domain: undeclared Cargo dependency")


def check_entry(code, api, path):
    calls = set(re.findall(r"\bprovenance\s*::\s*([\w:]+)", code))
    verify(api["entries"][path] in calls and calls <= set(api["adapter_api"]),
           f"{path}: unexpected application entry points {calls}")
    verify(api["storage_prefix"] not in code and not re.search(r"use\s+[^;]*\bprovenance\b", code),
           f"{path}: access provenance through the named facade")


def check_inbox(code, contract, path):
    private_table = re.compile(r"\b(?:" + "|".join(map(re.escape, contract["private_tables"])) + r")\b")
    verify(not private_table.search(code), f"{path}: use frozen block projection")


def check_grant_reader(code, contract, path):
    verify('"' + contract["storage_kind"] + '"' not in code, f"{path}: use the grant record adapter")


def expect_rejection(check, *args):
    try:
        check(*args)
    except ContractError:
        return
    raise ContractError("Negative fixture escaped the boundary")


def check_sources(spec, root=ROOT):
    for path in spec["provenance"]["callers"]:
        check_entry((root / path).read_text(), spec["provenance"], path)
    for path in spec["workspace_inbox"]["sources"]:
        check_inbox((root / path).read_text(), spec["workspace_inbox"], path)
    for section, check in (("workspace_inbox", check_inbox), ("grant_storage", check_grant_reader)):
        path = spec[section]["negative_fixture"]
        expect_rejection(check, (root / path).read_text(), spec[section], path)
    gc = spec["retention"]["consumer"]
    verify(spec["provenance"]["storage_prefix"] not in (root / gc).read_text(), "GC must use the provenance retention API")
    grants = spec["grant_storage"]
    for path in grants["sources"]:
        check_grant_reader((root / path).read_text(), grants, path)
    verify('"' + grants["storage_kind"] + '"' in (root / grants["adapter"]).read_text(), "Grant adapter missing storage")
    for file in (root / spec["core"]["root"]).rglob("*.rs"):
        imports = re.findall(r'(?:include(?:_str|_bytes)?!\(\s*|#\[path\s*=\s*)"([^"]+)"', file.read_text())
        for target in imports:
            resolved = (file.parent / target).resolve()
            verify(not any(resolved.is_relative_to((root / p).resolve()) for p in spec["core"]["excluded_sources"]),
                   f"{file}: imports excluded source {target}")


def isolated_domain(contract, root=ROOT):
    package = tomllib.loads((root / "Cargo.toml").read_text())
    manifest = ["[package]", 'name="an-domain-boundary"', 'version="0.0.0"', 'edition="2021"', "[dependencies]"]
    for name in contract["dependencies"]:
        dependency = package["dependencies"][name]
        if isinstance(dependency, dict):
            fields = ", ".join(f"{key} = {json.dumps(value)}" for key, value in dependency.items())
            manifest.append(f"{name} = {{ {fields} }}")
        else:
            manifest.append(f"{name} = {json.dumps(dependency)}")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        (folder / "Cargo.toml").write_text("\n".join(manifest))
        (folder / "src").mkdir()
        for source, valid in ((contract["source"], True), (contract["negative_fixture"], False)):
            shutil.copy(root / source, folder / "src/lib.rs")
            check = subprocess.run(["cargo", "check", "--quiet", "--offline", "--target-dir", root / "target/architecture"],
                                   cwd=folder, text=True, capture_output=True)
            if valid:
                verify(check.returncode == 0, check.stderr)
            else:
                verify(check.returncode != 0 and "unresolved import" in check.stderr, "Dependency fixture escaped the domain")


def check(root=ROOT):
    spec = tomllib.loads((root / "architecture.toml").read_text())
    validate(spec, root)
    check_sources(spec, root)
    isolated_domain(spec["domain"], root)


if __name__ == "__main__":
    try:
        check()
    except (ContractError, OSError, tomllib.TOMLDecodeError) as error:
        raise SystemExit(str(error)) from None
