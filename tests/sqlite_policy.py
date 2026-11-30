"""Run repository Clippy and prove the SQLite constructor policy with compiled fixtures."""
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def check():
    env = {**os.environ, "CLIPPY_CONF_DIR": str(ROOT)}
    subprocess.run(["cargo", "clippy", "--offline", "--all-targets", "--", "-D", "warnings"],
                   cwd=ROOT, env=env, check=True)
    package = tomllib.loads((ROOT / "Cargo.toml").read_text())
    policy = tomllib.loads((ROOT / "clippy.toml").read_text())["disallowed-methods"]
    methods = {entry["path"].rsplit("::", 1)[1] for entry in policy}
    if package["lints"]["clippy"]["disallowed_methods"] != "deny":
        raise ValueError("SQLite constructor policy must be deny")
    fixture = (ROOT / "tests/fixtures/sqlite-constructors.rs").read_text()
    if methods != set(re.findall(r"Db::(\w+)\(", fixture)):
        raise ValueError("SQLite constructor fixture and configured deny list differ")
    # Keep the fixture's dependency and lint level tied to the production manifest.
    dep = package["dependencies"]["rusqlite"]
    fields = ", ".join(f"{k} = {json.dumps(v)}" for k, v in dep.items())
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        (root / "src").mkdir()
        (root / "Cargo.toml").write_text(
            '[package]\nname="an-sqlite-policy"\nversion="0.0.0"\nedition="2021"\n'
            f'[dependencies]\nrusqlite = {{ {fields} }}\n'
            '[lints.clippy]\ndisallowed_methods="deny"\n')
        for valid in (False, True):
            code = fixture
            if valid:
                code = ('#[expect(clippy::disallowed_methods, reason="isolated connection factory")]\n'
                        'mod factory {\n' + fixture + '\n}\n'
                        '#[cfg(test)]\n#[allow(clippy::disallowed_methods, reason="isolated test databases")]\n'
                        'mod tests {\n' + fixture + '\n}\n')
            (root / "src/lib.rs").write_text(code)
            result = subprocess.run(["cargo", "clippy", "--offline", "--all-targets", "--message-format=json",
                                     "--target-dir", str(ROOT / "target/sqlite-policy"), "--", "-D", "warnings"],
                                    cwd=root, env=env, text=True, capture_output=True)
            if valid:
                if result.returncode:
                    raise ValueError(f"Legal SQLite exceptions rejected:\n{result.stdout}\n{result.stderr}")
            else:
                messages = [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
                diagnostics = [row["message"] for row in messages if row.get("reason") == "compiler-message"]
                violations = [d for d in diagnostics if (d.get("code") or {}).get("code") == "clippy::disallowed_methods"]
                matched = {method for method in methods
                           if any(f"::{method}`" in d["message"] for d in violations)}
                if result.returncode == 0 or matched != methods:
                    raise ValueError(f"SQLite constructors escaped lint: {methods - matched}\n{result.stdout}\n{result.stderr}")
    print("SQLite policy: all prohibited constructors rejected; factory and test exceptions accepted")


if __name__ == "__main__":
    check()
