"""Check declared boundaries; text checks are conservative, not a Rust/SQL parser."""

import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

import graph_boundaries as graph

ROOT = Path(__file__).resolve().parents[1]
# Retire these ceilings with their corresponding pending_removal entries.
PENDING_WRITE_LIMITS = {
    "src/graph/model.rs::schedule": 4,  # Three commits and observe(db, ...) after reservation.
    "src/graph/scheduler.rs::step": 3,  # observe, model::schedule and run::schedule on db.
    "src/graph/scheduler/presentation.rs::schedule": 2,
    "src/graph/scheduler/run.rs::project_run_outputs": 1,
    "src/graph/scheduler/run.rs::schedule": 1,
    "src/instances/submission.rs::submit": 3,
}
FIELDS = {
    "domain": {"source": str, "dependencies": list, "negative_fixture": str},
    "provenance": {"entries": dict, "callers": list, "adapter_api": list, "storage_prefix": str},
    "core": {"root": str, "excluded_sources": list},
    "workspace_inbox": {"sources": list, "private_tables": list, "negative_fixture": str},
    "retention": {"consumer": str},
    "evidence_projection": {"sources": list, "internal_outputs": list, "pending_removal": list, "negative_fixture": str},
    "graph_transition": {"sources": list, "borrowers": list, "pending_removal": list, "negative_fixture": str},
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
            verify(type(value) is kind, f"{section}.{key}: expected {kind.__name__}")
            if key not in ("pending_removal", "internal_outputs", "borrowers"):
                verify(value, f"{section}.{key}: empty value")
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
    for section in ("evidence_projection", "graph_transition"):
        roles = spec[section]
        seen = set()
        for role, entries in roles.items():
            if role == "negative_fixture":
                continue
            sites = set()
            for entry in entries:
                site, separator, expression = entry.partition(" | ")
                verify(bool(separator) == (role == "internal_outputs") and (not separator or expression.strip()),
                       f"{section}.{role}: invalid site {entry}")
                path, sep, name = site.partition("::")
                verify(sep and re.fullmatch(r"\w+(?:::\w+)*", name) and path.endswith(".rs"),
                       f"{section}.{role}: expected Rust path::function")
                verify(path_in(root, path).is_relative_to(core), f"Source outside core: {path}")
                sites.add(site)
            verify(not seen.intersection(sites), f"{section}: overlapping roles")
            seen.update(sites)
    for section in ("domain", "workspace_inbox", "grant_storage", "evidence_projection", "graph_transition"):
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


def check_graph(functions, spec, path, calls):
    projection = spec["evidence_projection"]
    transition = spec["graph_transition"]
    seen = set()
    hits = set()
    for name, signature, body in functions:
        site = f"{path}::{name}"
        if site in seen:
            registered = (entry.partition(" | ")[0] for rule in (projection, transition)
                          for entries in rule.values() if isinstance(entries, list) for entry in entries)
            verify(site not in registered, f"Ambiguous graph boundary function: {site}")
        seen.add(site)
        if site not in projection["sources"]:
            for expr in graph.evidence_outputs(signature, body):
                if site in projection["pending_removal"]:
                    hits.add(("evidence_projection", site))
                    break
                entry = site + " | " + " ".join(expr.split())
                verify(entry in projection["internal_outputs"],
                       f"{site}: private graph evidence in response; use a designated projection")
                hits.add(("evidence_projection", entry))
        role = graph.writer_role(signature, body, calls)
        if role:
            allowed = site in transition["sources"] or site in transition["pending_removal"]
            verify(allowed or (role == "borrower" and site in transition["borrowers"]),
                   f"{site}: standalone graph transition write/commit; borrow the owner's transaction")
            if site in transition["pending_removal"]:
                verify(site in PENDING_WRITE_LIMITS and
                       graph.pending_write_count(signature, body, calls) <= PENDING_WRITE_LIMITS[site],
                       f"{site}: pending graph transition writes/commits may only shrink")
            hits.add(("graph_transition", site))
    return seen, hits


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
    by_path = {}
    for file in (root / spec["core"]["root"]).rglob("*.rs"):
        code = file.read_text()
        by_path[file.relative_to(root).as_posix()] = list(graph.functions(code))
        imports = re.findall(r'(?:include(?:_str|_bytes)?!\(\s*|#\[path\s*=\s*)"([^"]+)"', code)
        for target in imports:
            resolved = (file.parent / target).resolve()
            verify(not any(resolved.is_relative_to((root / p).resolve()) for p in spec["core"]["excluded_sources"]),
                   f"{file}: imports excluded source {target}")

    # Include the negative files in the same Rust function/call inventory.
    fixture_paths = {spec[section]["negative_fixture"] for section in ("evidence_projection", "graph_transition")}
    for path in fixture_paths:
        by_path[path] = list(graph.functions((root / path).read_text()))
    calls = graph.borrowed_calls(by_path)
    seen, hits = set(), set()
    for path, functions in by_path.items():
        if path in fixture_paths:
            expect_rejection(check_graph, functions, spec, path, calls[path])
        else:
            sites, matches = check_graph(functions, spec, path, calls[path])
            seen.update(sites)
            hits.update(matches)

    for section in ("evidence_projection", "graph_transition"):
        rule = spec[section]
        for site in rule["sources"]:
            verify(site in seen, f"{section}: unknown source {site}")
            if section == "graph_transition":
                verify((section, site) in hits, f"{section}: remove stale owner {site}")
        for site in rule["pending_removal"] + rule.get("internal_outputs", []) + rule.get("borrowers", []):
            verify((section, site) in hits, f"{section}: remove stale entry {site}")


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
