"""Exercise contract mistakes and actual boundary violations through the same checks."""
import copy
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import architecture as a


class ArchitectureTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.inventory = {p.relative_to(a.ROOT).as_posix(): list(a.graph.functions(p.read_text()))
                         for p in (a.ROOT / "src").rglob("*.rs")}

    def setUp(self):
        self.spec = tomllib.loads((a.ROOT / "architecture.toml").read_text())

    def check_rust(self, code, spec, path):
        functions = list(a.graph.functions(code))
        calls = a.graph.borrowed_calls(self.inventory | {path: functions})
        a.check_graph(functions, spec, path, calls[path])

    def test_packaged_native_core_includes_test_modules(self):
        listing = subprocess.check_output(
            ["cargo", "package", "--offline", "--allow-dirty", "--list"], cwd=a.ROOT, text=True)
        modules = {p.relative_to(a.ROOT).as_posix() for p in (a.ROOT / "tests/native_core").rglob("*.rs")}
        self.assertIn("tests/native_core/projection.rs", modules)
        self.assertFalse(modules.difference(listing.splitlines()))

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
                    if (value and type(value) is kind) or (value == [] and field in ("pending_removal", "internal_outputs", "borrowers")):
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
                for value in (["duplicate"] * 2, [7], [" "]):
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
            ("provenance", "entries", {"src/cli.rs": "execute"}),
            ("provenance", "adapter_api", ["authenticate"]),
            ("provenance", "entries", {"src/cli.rs": 7}),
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
        a.check_entry("provenance::execute(task, action, args)", api, "src/cli.rs")
        for code in ("provenance::execute(); provenance::query::trace();",
                     "use crate::provenance as pv; provenance::execute();",
                     'provenance::execute(); query("pv_block");'):
            with self.assertRaises(a.ContractError):
                a.check_entry(code, api, "src/cli.rs")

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

    def test_graph_fixtures_use_the_production_scan(self):
        for section, message in (("evidence_projection", "private graph evidence in response"),
                                 ("graph_transition", "standalone graph transition write/commit")):
            path = self.spec[section]["negative_fixture"]
            code = (a.ROOT / path).read_text()
            # Also inject the identical function into a real owner module. File
            # membership alone must never authorize a new response or commit.
            for location in (path, "src/graph.rs", "src/graph/projection/mod.rs"):
                with self.subTest(section=section, location=location), self.assertRaisesRegex(a.ContractError, message):
                    self.check_rust(code, self.spec, location)

    def test_graph_exception_sets_may_only_shrink(self):
        # When retiring debt, delete its entry from this baseline in the same
        # change. Pin identities as well as sizes to catch one-for-one swaps.
        # Cap the matched output/commit sites *inside* a pending function as
        # well. A second standalone commit must not inherit the first one's pass.
        baseline = {
            "evidence_projection": {},
            "graph_transition": a.PENDING_WRITE_LIMITS,
        }
        projection = self.spec["evidence_projection"]
        self.assertLessEqual(len(projection["sources"]), 37)  # Step 2 retired seven of the original 44.
        self.assertTrue({"src/graph.rs::dispatch", "src/graph.rs::say", "src/graph/attempt.rs::read"}
                        .isdisjoint(projection["sources"]))
        for section, original in baseline.items():
            pending = self.spec[section]["pending_removal"]
            with self.subTest(section=section):
                self.assertFalse(set(pending) - original.keys(), f"{section}: pending_removal may only shrink")
                self.assertFalse(set(self.spec[section]["sources"]) & original.keys(),
                                 f"{section}: do not promote pending removals to permanent owners")
            if section == "graph_transition":
                continue  # check_graph enforces these write ceilings on every scan.
            for site in pending:
                path, function = site.split("::", 1)
                for name, signature, body in self.inventory[path]:
                    if name != function:
                        continue
                    count = len(list(a.graph.evidence_outputs(signature, body)))
                    self.assertLessEqual(count, original[site], f"{site}: pending sites may only shrink")

    def test_explicit_private_return_before_safe_default(self):
        for result, body in (('Result<Value>', 'return get(db, "graph", task);'),
                             ('Result<Value>', 'if show { return get(db, "graph", task); } Ok(Value::Null)'),
                             ('Value', 'if show { return graph.get("private").cloned().unwrap(); } Value::Null')):
            with self.subTest(body=body), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust('fn leak(db: &Connection, graph: &Value) -> ' + result + ' {' + body + '}',
                                self.spec, "src/unlisted.rs")

    def test_captured_evidence_in_format_macros(self):
        for call in ('println!("{graph}")', 'format!("{graph:?}")', 'eprint!("{graph:#?}")',
                     'write!(out, r#"{{prefix}} {graph}"#)', 'format_args!("{graph}")',
                     'assert_eq!(a, b, "unexpected {graph}")'):
            with self.subTest(call=call), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust('fn leak(graph: &Value) {' + call + ';}', self.spec, "src/unlisted.rs")
        self.check_rust('fn safe(graph: &Value) { let msg = "{graph}"; println!("graph {{graph}}");'
                        ' println!("{}", "{graph}"); println!("{graph}", graph = "public"); }',
                        self.spec, "src/unlisted.rs")

    def test_private_instruction_and_intent_storage(self):
        for kind in ("intent", "intent_history", "instruction_selection"):
            with self.subTest(kind=kind), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust(f'fn leak(db: &Connection) -> Result<Value> {{ get(db, "{kind}", id) }}',
                                self.spec, "src/unlisted.rs")

    def test_anyhow_response_formats(self):
        for expr in ('anyhow::anyhow!("bad {activity:?}")',
                     'anyhow::bail!("invalid attempt {}", activity["id"])',
                     'ensure!(valid, "invalid {detail}", detail = activity["id"])',
                     'result.context(format!("invalid {activity}"))',
                     'result.with_context(|| format!("invalid {}", activity["id"]))'):
            with self.subTest(expr=expr), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust('fn leak(activity: &Value) {' + expr + ';}', self.spec, "src/unlisted.rs")
        self.check_rust('fn safe(activity: &Value) { ensure!(activity.is_null(), "expected null");'
                        ' result.context("literal {activity}"); }', self.spec, "src/unlisted.rs")

    def test_registered_model_owners_write_through_their_parameter(self):
        for helper, args in (('release_unsent', 'id, reason'), ('reconcile_sends', 'task')):
            body = f'{{ model::{helper}(db, {args})?; }}'
            with self.subTest(helper=helper), self.assertRaisesRegex(a.ContractError, "forward: standalone"):
                self.check_rust('fn forward(db: &Connection)' + body, self.spec, "src/unlisted.rs")
            self.check_rust('fn forward(db: &Transaction)' + body, self.spec, "src/unlisted.rs")

        # An owner that writes only inside its own transaction does not make
        # the caller a writer through the supplied handle.
        path = "src/unlisted.rs"
        self.spec["graph_transition"]["sources"].append(path + "::settle")
        self.check_rust('fn settle(db: &mut Connection) { let tx = db.transaction()?;'
                        ' put(&tx, "model_call", id, call)?; tx.commit()?; }'
                        'fn forward(db: &mut Connection) { settle(db); }', self.spec, path)

    def test_transitive_transaction_helpers_identify_commit_owner(self):
        # Outer-to-inner source order requires propagation beyond one pass.
        helpers = ('fn outer(tx: &Transaction) { middle(tx); }'
                   'fn middle(tx: &Transaction) { control::finish(tx, task, record, graph); }')
        self.check_rust(helpers, self.spec, "src/unlisted.rs")
        with self.assertRaisesRegex(a.ContractError, "replace: standalone"):
            self.check_rust('fn replace(db: &mut Connection) { let tx = db.transaction()?;'
                            ' outer(&tx); tx.commit()?; }' + helpers, self.spec, "src/unlisted.rs")

    def test_literal_query_parameters_expose_protected_rows(self):
        for kind_param in ('params!["graph", id]', 'rusqlite::params!["instruction_selection", id]',
                           '["model_call", id]'):
            body = ('fn lookup(db: &Connection) -> Result<Value> { let row = db.query_row('
                    '"SELECT body FROM objects WHERE kind=? AND id=?", '
                    + kind_param + ', |row| row.get(0))?; Ok(row) }')
            with self.subTest(params=kind_param), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust(body, self.spec, "src/unlisted.rs")
            self.check_rust(body.replace(kind_param, 'params!["task", "graph"]'), self.spec, "src/unlisted.rs")

    def test_execute_batch_checks_later_statements(self):
        batch = '''r#"BEGIN; UPDATE objects SET body='{}' WHERE kind='graph'; COMMIT;"#'''
        for receiver in ('let db = connect()?;', ''):
            signature = '()' if receiver else '(db: &Transaction)'
            with self.subTest(signature=signature), self.assertRaisesRegex(a.ContractError, "update: standalone"):
                self.check_rust(f'fn update{signature} {{ {receiver} db.execute_batch({batch})?; }}',
                                self.spec, "src/unlisted.rs")
        self.check_rust('fn update(db: &Transaction) { db.execute_batch("SELECT 1; '
                        '''UPDATE objects SET body=';' WHERE kind='graph'")?; }''',
                        self.spec, "src/unlisted.rs")

    def test_instruction_selection_borrowed_writer(self):
        for write in ('put(db, "instruction_selection", key, selection)',
                      'provenance::instruction::capture(db, task, seen, cursor, selection, recipient)',
                      'provenance::capture_instruction_selection(db, task, seen, cursor, selection, recipient)'):
            with self.subTest(write=write), self.assertRaisesRegex(a.ContractError, "record: standalone"):
                self.check_rust('fn record(db: &Connection) {' + write + '?;}', self.spec, "src/unlisted.rs")
            self.check_rust('fn record(db: &Transaction) {' + write + '?;}', self.spec, "src/unlisted.rs")

    def test_forwarding_a_connection_to_a_registered_borrower(self):
        for call in ('control::finish', 'permission::gate'):
            # The control helper writes directly. The registered gate forwards again.
            args = 'task, record, graph' if call == 'control::finish' else 'task, op, scope, details, request, flow'
            body = f'{{ {call}(db, {args}); }}'
            with self.subTest(call=call), self.assertRaisesRegex(a.ContractError, "forward: standalone graph transition"):
                self.check_rust('fn forward(db: &Connection)' + body, self.spec, "src/unlisted.rs")
            self.check_rust('fn forward(db: &Transaction)' + body, self.spec, "src/unlisted.rs")
            registered = copy.deepcopy(self.spec)
            registered["graph_transition"]["borrowers"].append("src/unlisted.rs::forward")
            self.check_rust('fn forward(db: &Connection)' + body, registered, "src/unlisted.rs")

    def test_second_pending_autocommit_on_another_connection(self):
        path = "src/graph/scheduler/run.rs"
        _, signature, body = next(fn for fn in self.inventory[path] if fn[0] == "schedule")
        setup, _, tail = body.rpartition("Ok(())")

        def inject(extra):
            code = 'fn schedule' + signature + '{' + setup + extra + ' Ok(())' + tail + '}'
            self.check_rust(code, self.spec, path)

        for extra in ('let other = connect()?; put(&other, "graph", task, graph)?;',
                      'let other = connect()?; control::finish(&other, task, record, graph)?;',
                      """let other = connect()?; other.execute("DELETE FROM objects WHERE kind='graph'", [])?;""",
                      'let other = db.transaction()?; { let other = connect()?; put(&other, "graph", task, graph)?; }'):
            with self.subTest(extra=extra), self.assertRaisesRegex(a.ContractError, "writes/commits may only shrink"):
                inject(extra)
        inject('let other = db.transaction()?; put(&other, "graph", task, graph)?;')

    def test_fixed_array_signature_after_bodyless_declaration(self):
        code = ('trait Reader { fn declaration(key: &[u8; 32]); }'
                'fn leak(key: &[u8; 32], graph: &Value) -> Value { graph.clone() }')
        with self.assertRaisesRegex(a.ContractError, "leak: private graph evidence"):
            self.check_rust(code, self.spec, "src/unlisted.rs")
        self.assertEqual([fn[0] for fn in a.graph.functions(code)], ["leak"])

    def test_projection_alias_in_serializers_and_method_chains(self):
        for result, output in (("()", "serde_json::to_string(&g).unwrap();"),
                               ("Value", 'json!({"raw": g})'),
                               ("Value", 'g.get("private").cloned().unwrap_or(Value::Null)')):
            with self.subTest(output=output), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust(f'fn leak(graph: &Value) -> {result} {{ let g = graph; {output} }}',
                                self.spec, "src/unlisted.rs")

    def test_graph_projection_sources_and_serializers(self):
        for expr in ('json!(graph["events"])', 'serde_json::to_value(graph.get("nodes"))?',
                     'graph["activity"].clone()', 'get(db, "model_call", id)?',
                     'find(db, "request", id)?', 'graph["model_calls"].clone()'):
            with self.subTest(expr=expr), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust("fn expose(graph: &Value) -> Result<Value> { Ok(" + expr + ") }",
                              self.spec, "src/unlisted.rs")
        for body in ('let raw = get(db, "graph_message", id)?; Ok(raw["receipt"].clone())',
                     'let mut out = json!({}); out["nested"] = graph["activity"].clone(); Ok(out)'):
            with self.subTest(body=body), self.assertRaisesRegex(a.ContractError, "private graph evidence"):
                self.check_rust("fn expose(db: &Connection, graph: &Value) -> Result<Value> {" + body + "}",
                              self.spec, "src/unlisted.rs")
        with self.assertRaisesRegex(a.ContractError, "private graph evidence"):
            self.check_rust('fn leak(node: &Value) -> Value { json!(node["future_field"]) }',
                            self.spec, "src/unlisted.rs")
        with self.assertRaisesRegex(a.ContractError, "private graph evidence"):
            self.check_rust('fn emit(out: File, event: &Value) { serde_json::to_writer(out, event).unwrap(); }',
                          self.spec, "src/unlisted.rs")
        with self.assertRaisesRegex(a.ContractError, "private graph evidence"):
            self.check_rust('fn fill(out: &mut Value, graph: &Value) { out["raw"] = graph["nodes"].clone(); }',
                            self.spec, "src/unlisted.rs")
        self.check_rust('fn inspect(graph: &Value) -> Result<()> { check(&graph["activity"])?; Ok(()) }',
                      self.spec, "src/unlisted.rs")

    def test_graph_companion_write_in_called_helper(self):
        code = ('fn save_plan(tx: &Transaction) { put(tx, "plan_state", id, value); }'
                'fn replace(db: &mut Connection) { let tx = db.transaction()?;'
                ' save_plan(&tx); tx.commit()?; }')
        with self.assertRaisesRegex(a.ContractError, "replace: standalone graph transition"):
            self.check_rust(code, self.spec, "src/unlisted.rs")

    def test_legacy_borrower_cannot_autocommit_on_a_fresh_connection(self):
        code = ('fn rogue(task: &str, graph: &mut Value) -> Result<()> {'
                ' let db = connect()?; control::finish(&db, task, record, graph) }')
        with self.assertRaisesRegex(a.ContractError, "standalone graph transition"):
            self.check_rust(code, self.spec, "src/unlisted.rs")

    def test_graph_roles_are_disjoint_and_paths_are_checked(self):
        for section, key, entry in (
            ("graph_transition", "borrowers", "src/graph.rs::dispatch"),
            ("evidence_projection", "sources", "src/graph.rs"),
            ("graph_transition", "sources", "tests/architecture.rs::backend_boundaries"),
            ("evidence_projection", "internal_outputs", "src/graph/plan.rs::target"),
        ):
            with self.subTest(section=section, key=key):
                bad = copy.deepcopy(self.spec)
                bad[section][key].append(entry)
                with self.assertRaises(a.ContractError):
                    a.validate(bad)

    def test_graph_transaction_owner_and_borrower(self):
        self.check_rust('fn write(tx: &Transaction) { put(tx, "graph", id, graph)?; }',
                      self.spec, "src/unlisted.rs")
        self.check_rust('fn read(db: &mut Connection) { let tx = db.transaction()?;'
                      ' get(&tx, "graph", task)?; tx.commit()?; }', self.spec, "src/unlisted.rs")
        for body in ('put(&local, "graph_ready", id, value)?;',
                     'put(&tx, "request", id, value)?; tx.commit()?;',
                     'put(&tx, "effect", id, value)?; tx.commit()?;',
                     'control::apply(&tx, task, t, graph, args)?; tx.commit()?;',
                     """tx.execute("UPDATE objects SET body=? WHERE kind='graph' AND id=?", args)?; tx.commit()?;"""):
            with self.subTest(body=body), self.assertRaisesRegex(a.ContractError, "standalone graph transition"):
                self.check_rust("fn instruct(tx: &Connection) {" + body + "}", self.spec, "src/graph/instructions.rs")

    def test_excluded_include_and_gc_storage_access(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            shutil.copytree(a.ROOT / "src", root / "src")
            for section in ("workspace_inbox", "grant_storage", "evidence_projection", "graph_transition"):
                name = self.spec[section]["negative_fixture"]
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(a.ROOT / name, root / name)
            a.check_sources(self.spec, root)
            injected = root / "src/injected.rs"
            injected.write_text('include!("../examples/business.rs");')
            with self.assertRaisesRegex(a.ContractError, "excluded source"):
                a.check_sources(self.spec, root)
            for section, failure in (("evidence_projection", "private graph evidence"),
                                     ("graph_transition", "standalone graph transition")):
                injected.write_text((root / self.spec[section]["negative_fixture"]).read_text())
                with self.subTest(section=section), self.assertRaisesRegex(a.ContractError, failure):
                    a.check_sources(self.spec, root)
            injected.write_text("")
            (root / self.spec["retention"]["consumer"]).write_text('query("pv_version");')
            with self.assertRaisesRegex(a.ContractError, "retention API"):
                a.check_sources(self.spec, root)


if __name__ == "__main__":
    unittest.main()
