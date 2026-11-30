"""Exercise contract mistakes and actual boundary violations through the same checks."""
import copy
from pathlib import Path
import tempfile
import tomllib
import unittest

import architecture as a


class ArchitectureTests(unittest.TestCase):
    def setUp(self):
        self.spec = tomllib.loads((a.ROOT / "architecture.toml").read_text())

    def test_current_contract_and_sources(self):
        a.validate(self.spec)
        a.check_sources(self.spec)

    def test_unknown_missing_and_mistyped_fields(self):
        bad = copy.deepcopy(self.spec)
        bad["typo"] = {}
        with self.assertRaises(a.ContractError):
            a.validate(bad)
        for section, fields in a.FIELDS.items():
            bad = copy.deepcopy(self.spec)
            del bad[section]
            with self.assertRaises(a.ContractError):
                a.validate(bad)
            for field, kind in fields.items():
                for value in (None, [], {}, "", 1, True):
                    if value and type(value) is kind:
                        continue
                    with self.subTest(section=section, field=field, value=value):
                        bad = copy.deepcopy(self.spec)
                        bad[section][field] = value
                        with self.assertRaises(a.ContractError):
                            a.validate(bad)
            for action in ("missing", "extra"):
                bad = copy.deepcopy(self.spec)
                if action == "missing":
                    del bad[section][next(iter(fields))]
                else:
                    bad[section]["typo"] = "ignored?"
                with self.assertRaises(a.ContractError):
                    a.validate(bad)

    def test_lists_reject_duplicates_and_wrong_elements(self):
        for section, fields in a.FIELDS.items():
            for field, kind in fields.items():
                if kind is not list:
                    continue
                for value in ([self.spec[section][field][0]] * 2, [7], [" "]):
                    bad = copy.deepcopy(self.spec)
                    bad[section][field] = value
                    with self.subTest(section=section, field=field), self.assertRaises(a.ContractError):
                        a.validate(bad)

    def test_references_and_roles(self):
        for section, field, value in (
            ("domain", "source", "src/missing.rs"),
            ("domain", "source", "tests/fixtures/provenance-sqlite.rs"),
            ("domain", "dependencies", ["not_a_dependency"]),
            ("domain", "negative_fixture", "src/store.rs"),
            ("core", "excluded_sources", ["src/provenance"]),
            ("provenance", "entries", {"src/main.rs": "execute"}),
            ("provenance", "adapter_api", ["authenticate"]),
            ("provenance", "entries", {"src/main.rs": 7}),
            ("workspace_inbox", "private_tables", ["pv_.*"]),
            ("grant_storage", "sources", [self.spec["grant_storage"]["adapter"]]),
        ):
            bad = copy.deepcopy(self.spec)
            bad[section][field] = value
            with self.subTest(section=section, field=field), self.assertRaises(a.ContractError):
                a.validate(bad)

    def test_paths_cannot_escape_or_alias(self):
        with tempfile.TemporaryDirectory() as folder, tempfile.TemporaryDirectory() as outside:
            root = Path(folder)
            (root / "file").touch()
            (root / "link").symlink_to(outside, target_is_directory=True)
            Path(outside, "file").touch()
            self.assertEqual(a.path_in(root, "file"), root.resolve() / "file")
            for name in ("../file", "/file", "./file", "link/file", "missing", "."):
                with self.subTest(name=name), self.assertRaises(a.ContractError):
                    a.path_in(root, name)

    def test_entry_rejects_bypasses_but_accepts_facade(self):
        api = self.spec["provenance"]
        a.check_entry("provenance::execute(task, action, args)", api, "src/main.rs")
        for code in ("provenance::execute(); provenance::query::trace();",
                     "use crate::provenance as pv; provenance::execute();",
                     'provenance::execute(); query("pv_block");'):
            with self.assertRaises(a.ContractError):
                a.check_entry(code, api, "src/main.rs")

    def test_sql_and_grant_fixtures_use_production_predicates(self):
        for section, check, good in (
            ("workspace_inbox", a.check_inbox, "SELECT body FROM frozen_blocks"),
            ("grant_storage", a.check_grant_reader, "GrantRecord::load(db, id)"),
        ):
            contract = self.spec[section]
            check(good, contract, "valid")
            bad = (a.ROOT / contract["negative_fixture"]).read_text()
            with self.assertRaises(a.ContractError):
                check(bad, contract, "invalid")
            with self.assertRaises(a.ContractError):
                a.expect_rejection(check, good, contract, "ineffective fixture")

    def test_excluded_include_and_gc_storage_access(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            paths = {self.spec["retention"]["consumer"], self.spec["grant_storage"]["adapter"],
                     *self.spec["provenance"]["callers"], *self.spec["workspace_inbox"]["sources"],
                     *self.spec["grant_storage"]["sources"],
                     self.spec["workspace_inbox"]["negative_fixture"], self.spec["grant_storage"]["negative_fixture"]}
            for name in paths:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text((a.ROOT / name).read_text())
            a.check_sources(self.spec, root)
            injected = root / "src/injected.rs"
            injected.write_text('include!("../examples/business.rs");')
            with self.assertRaisesRegex(a.ContractError, "excluded source"):
                a.check_sources(self.spec, root)
            injected.write_text("")
            (root / self.spec["retention"]["consumer"]).write_text('query("pv_version");')
            with self.assertRaisesRegex(a.ContractError, "retention API"):
                a.check_sources(self.spec, root)


if __name__ == "__main__":
    unittest.main()
