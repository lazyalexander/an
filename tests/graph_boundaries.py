"""Guard the graph's Rust response builders and SQLite writers.

These predicates recognize literal fields/kinds, local JSON aliases, common
return/serialization forms and visible chains of calls to borrowed writers. They do not
expand macros or SQL, resolve arbitrary Rust aliases, or prove interprocedural
data flow, reader authority or crash atomicity. An &Connection may dereference
a transaction or be in SQLite autocommit mode, hence the separate borrower role.
"""
import re
import sqlite3
from pathlib import PurePosixPath
from typing import NamedTuple


# Use Rust function boundaries so a neighbouring reader/writer cannot confer
# privileges. Ignore braces in comments, char, ordinary and raw string literals.
# This handles the source forms used here, not macro expansion or name resolution.
LEXEME = re.compile(
    r'//[^\n]*|/\*.*?\*/|(?:br|r)(?P<hash>\#*)".*?"(?P=hash)|'
    r'"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\\n])\'', re.S)
FUNCTION = re.compile(r'\bfn\s+(\w+)\b')
SIGNATURE_DELIMITER = re.compile(r'[\[({;]')
DELIMITER = re.compile(r'[()\[\]{}]')
EXPR_DELIMITER = re.compile(r'[,;()\[\]{}]')
MODULE = re.compile(r'\bmod\s+(\w+)\s*\{')


def mask(code):
    return LEXEME.sub(lambda m: ' ' * len(m[0]), code)


def group_ends(masked):
    ends = {}
    stack = []
    for match in DELIMITER.finditer(masked):
        if match[0] in '([{':
            stack.append(match.start())
        elif stack:
            ends[stack.pop()] = match.start()
    return ends


def next_outside(pattern, masked, ends, start):
    """Find a separator, skipping balanced groups encountered on the way."""
    while match := pattern.search(masked, start):
        pos = match.start()
        if pos not in ends:
            return pos
        start = ends[pos] + 1
    return len(masked)


def functions(source):
    code = LEXEME.sub(lambda m: ' ' if m[0].startswith('/') else m[0], source)
    masked = mask(code)
    ends = group_ends(masked)
    modules = [(m[1], m.end() - 1, ends[m.end() - 1]) for m in MODULE.finditer(masked)
               if m.end() - 1 in ends]
    for match in FUNCTION.finditer(masked):
        start = match.end()
        while token := SIGNATURE_DELIMITER.search(masked, start):
            start = token.start()
            if masked[start] in '{;' or start not in ends:
                break
            start = ends[start] + 1
        if start in ends and masked[start] == '{':
            parents = [name for name, lo, hi in modules if lo < start < hi]
            yield "::".join([*parents, match[1]]), masked[match.end():start], code[start + 1:ends[start]]


# Treat the entire stored row/container as sensitive, including unknown keys.
TRANSITION_KINDS = (r'graph(?:_submission|_message|_ready|_draft|_delivery|_evidence_request)?'
                    r'|model_call|request|publication_release|plan_(?:revision|state|review|idempotency)')
KINDS = TRANSITION_KINDS + r'|intent(?:_history)?|instruction_selection'
LOAD = rf'\b(?:get|find)\s*\([^,;]+,\s*"(?:{KINDS})"'
SQL_READ = re.compile(
    rf"\bkind\s*=\s*'(?:{KINDS})'|\bFROM\s+pv_(?:point|node_history|node)\b|"
    r'include_str!\(\s*"(?:[^"]*/)?(?:pending|history)\.sql"', re.I)
QUERY_PARAMS = re.compile(r'\bquery_row\s*\(\s*(?:r#*)?"(?P<sql>[^"]*)"#*\s*,\s*'
                          r'(?:[\w:]*params!\s*)?\[', re.I)
KIND_PARAM = re.compile(r'\bkind\s*=\s*(?=\?)', re.I)
PLACEHOLDER = re.compile(r"'(?:''|[^'])*'|\?(\d*)")
FIELD = re.compile(
    r'(?:\[\s*|\.get\s*\(\s*)"(?:activity|events|nodes|model_calls|requests|evidence)"|'
    r'\b(?:graph|checkpoint)\s*(?:\[\s*|\.get\s*\(\s*)"plan"|'
    r'\b(?:event|e)\s*(?:\[\s*|\.get\s*\(\s*)"data"|'
    r'\b(?:node|state|activity)\s*(?:\[\s*|\.get\s*\(\s*)'
    r'"(?:bindings|outputs|response|error|actions|argv|package|attempt|run)"')
# Capture the current direct return, serialization, and incremental response
# forms. A JSON value can be put straight on the wire by CLI/MCP. A json!
# inside a unit-returning writer alone is just an in-memory/storage value.
SINK = re.compile(r'(?<![.\w])(?P<call>Ok|json!|(?:serde_json::)?to_(?:value|string|vec|writer)'
                  r'(?:_pretty)?|display)\s*\(')
# Number of leading arguments before the format literal.
FORMAT_ARG = dict.fromkeys(('format', 'format_args', 'format_args_nl', 'const_format_args',
                            'print', 'println', 'eprint', 'eprintln', 'panic', 'todo',
                            'unimplemented', 'unreachable', 'anyhow', 'bail'), 0)
FORMAT_ARG.update(dict.fromkeys(('write', 'writeln', 'assert', 'debug_assert', 'ensure'), 1))
FORMAT_ARG.update(dict.fromkeys(('assert_eq', 'assert_ne', 'debug_assert_eq', 'debug_assert_ne',
                                 'assert_matches', 'debug_assert_matches'), 2))
FORMAT = re.compile(r'\b(' + '|'.join(FORMAT_ARG) + r')\s*!\s*[(\[{]')
FORMAT_FIELD = re.compile(r'{{|}}|{(\w+)(?:\s*:[^{}]*)?\s*}')
RAW_PARAM = re.compile(r'\b(graph|checkpoint|activity|state|events?|nodes?|model_calls?|requests?|evidence)\s*:\s*'
                       r"&?\s*(?:'\w+\s+)?(?:mut\s+)?(?:\[\s*|Vec\s*<\s*)?(?:serde_json::)?Value\b")
ASSIGN = re.compile(r'\blet\s+(?:Some\(\s*)?(?:mut\s+)?(\w+)\s*\)?(?:\s*:\s*[^=;]+)?\s*'
                    r'=\s*([^;]+)')
JSON_RESULT = re.compile(r'\b(?:Value|JsonObject|CallToolResult)\b|^\s*(?:Result<)?String\b')


def arguments(body, masked, ends, start):
    end = ends[start - 1]
    while start < end:
        stop = next_outside(EXPR_DELIMITER, masked, ends, start)
        yield body[start:stop].strip()
        start = stop + 1


def reads_protected_kind(body, masked, ends):
    if SQL_READ.search(body):
        return True
    for query in QUERY_PARAMS.finditer(body):
        if masked[query.start()].isspace():
            continue
        sql = query['sql']
        kind = KIND_PARAM.search(sql)
        if not kind or not re.search(r'\bFROM\s+objects\b', sql, re.I):
            continue
        args = list(arguments(body, masked, ends, query.end()))
        highest = 0
        for param in PLACEHOLDER.finditer(sql):
            if param[1] is None:  # Quoted SQL text.
                continue
            slot = int(param[1]) if param[1] else highest + 1
            if param.start() == kind.end() and 0 < slot <= len(args):
                if re.fullmatch(rf'"(?:{KINDS})"', args[slot - 1]):
                    return True
            highest = max(highest, slot)
    return False


def format_outputs(body, masked, ends, captured, private):
    # Context::context(format!(...)) and with_context(|| format!(...)) use
    # this same scan of nested macros. A literal context has no interpolation.
    for call in FORMAT.finditer(masked):
        end = ends[call.end() - 1]
        args = list(arguments(body, masked, ends, call.end()))
        index = FORMAT_ARG[call[1]]
        if len(args) <= index:
            continue
        # Only the template captures identifiers. An explicit named argument
        # overrides capture; its right-hand side still carries evidence.
        names = set()
        values = []
        for arg in args[index + 1:]:
            named = re.match(r'(\w+)\s*=(?!=|>)', arg)
            if named:
                names.add(named[1])
                arg = arg[named.end():]
            values.append(arg)
        template = LEXEME.fullmatch(args[index])
        if (any(private(value) for value in values) or
                (template and any(m[1] in captured - names for m in FORMAT_FIELD.finditer(template[0])))):
            yield body[call.start():end + 1]


def evidence_outputs(signature, body):
    returns_json = JSON_RESULT.search(signature.partition("->")[2])
    raw = set(RAW_PARAM.findall(signature))
    load = re.compile(LOAD)

    def private(expr):
        code = mask(expr)
        return (not raw.isdisjoint(re.findall(r'\b\w+\b', code)) or
                any(not code[m.start()].isspace() for pattern in (FIELD, load) for m in pattern.finditer(expr)))

    # Follow simple local bindings. Do not taint the result of arbitrary
    # method/function calls just because a raw value was passed to them.
    for match in ASSIGN.finditer(body):
        rhs = match[2].lstrip('& ')
        if (re.match(r'(?:[\w:]+::)?' + LOAD, rhs) or
                (re.match(r'\w+\s*(?:\[|\.get\s*\()', rhs) and private(rhs)) or
                (re.match(r'\w+\s*\.(?:clone|cloned|as_ref)\s*\(', rhs) and private(rhs)) or
                rhs.strip() in raw):
            raw.add(match[1])

    out_params = set(re.findall(r'\b(out|output|response|result|view|row)\s*:\s*&mut\s+(?:serde_json::)?Value\b',
                                signature))
    for update in re.finditer(r'\b(\w+)(?:(?:\s*\[[^\]\n]+\])+\s*=(?!=)|\.(?:push|insert)\s*\()([^;]+);', body):
        if private(update[2]):
            raw.add(update[1])
            if update[1] in out_params:
                yield update[0]

    masked = mask(body)
    ends = group_ends(masked)
    # A display adapter can accept any JSON value, regardless of its name.
    captured = raw | set(re.findall(r'\b(\w+)\s*:\s*&?\s*(?:mut\s+)?(?:serde_json::)?Value\b', signature))
    yield from format_outputs(body, masked, ends, captured, private)

    sql_rows = returns_json and reads_protected_kind(body, masked, ends)
    for sink in SINK.finditer(masked):
        if sink['call'] in ('Ok', 'json!') and not returns_json:
            continue
        end = ends[sink.end() - 1]
        if private(body[sink.end():end]) or (sql_rows and sink['call'] != 'json!'):
            yield body[sink.start():end + 1]
    # Value-returning functions may also return a bare expression. Assigning
    # into a named response object is an escape even when Ok only names it.
    if returns_json:
        for ret in re.finditer(r'\breturn\b', masked):
            end = next_outside(EXPR_DELIMITER, masked, ends, ret.end())
            start = ret.end()
            while start < end and body[start].isspace():
                start += 1
            expr = body[start:end].rstrip()
            sink = SINK.match(masked, start)
            if sink and ends[sink.end() - 1] == start + len(expr) - 1:
                continue  # The complete return expression was already checked.
            if private(expr):
                yield expr
        tail = body[masked.rfind(';') + 1:].strip()
        if (re.match(r'(?:[\w:]+::)?(?:get|find)\s*\(|&?\w+\s*(?:$|\[|\.)', tail)
                and private(tail)):
            yield tail


# Detect registry writes (including SQLite autocommit), named borrowed writer
# calls at a commit site, and literal DML against the history tables. The
# caller's transaction may be named anything. General-purpose gates and run
# lifecycle records also serve non-graph operations; graph-specific calls /
# port updates are the markers for those paths.
WRITE_KINDS = TRANSITION_KINDS + '|effect|grant|instruction_selection'
STORE_WRITE = re.compile(rf'\b(?:put|save)\s*\(\s*([^,;]+?)\s*,\s*"(?:{WRITE_KINDS})"')
EXECUTE = re.compile(r'\b(\w+)\s*\.\s*(execute(?:_batch)?)\s*\(\s*(?=(?:r#*)?")')
SQL_WRITE = re.compile(
    r'(?:UPDATE|INSERT(?:\s+OR\s+\w+)?\s+INTO|REPLACE\s+INTO|DELETE\s+FROM)\s+'
    r'(pv_(?:point|node_history|node|published|flow|product)|objects)\b', re.I)
WRITE_MARKER = re.compile(rf"'(?:{WRITE_KINDS})'|\$\.port_revisions", re.I)
WRITE_PARAMS = re.compile(rf'\s*,\s*(?:[\w:]+!\s*)?\[[^\];]*?"(?:{WRITE_KINDS})"', re.I)
BORROWED = re.compile(r"\b(\w+)\s*:\s*&\s*(?:'\w+\s+)?(mut\s+)?"
                      r"(?:rusqlite::)?(Transaction|Connection)\b")


def batch_statements(sql):
    start = 0
    for separator in re.finditer(';', sql):
        statement = sql[start:separator.end()]
        if sqlite3.complete_statement(statement):
            yield statement.lstrip()
            start = separator.end()
    yield sql[start:].lstrip()


def sql_statements(body):
    for call in EXECUTE.finditer(body):
        literal = LEXEME.match(body, call.end())
        sql = literal[0].split('"', 1)[1].rsplit('"', 1)[0]
        if call[2] == 'execute_batch':
            for statement in batch_statements(sql):
                yield call, statement, False
        else:
            yield call, sql.lstrip(), bool(WRITE_PARAMS.match(body, literal.end()))


def write_receivers(body):
    for match in STORE_WRITE.finditer(body):
        yield match.start(), match[1].strip('& \n\t')
    for call, sql, bound_kind in sql_statements(body):
        write = SQL_WRITE.match(sql)
        if write and (write[1].lower() != 'objects' or WRITE_MARKER.search(sql) or bound_kind):
            yield call.start(), call[1]


def borrowed_calls(by_path):
    # Ownership authorizes the function's own commits. Independently, a
    # function can write through its borrowed handle, which affects its callers.
    writers = set()
    candidates = [(path, name, signature, body)
                  for path, inventory in by_path.items() for name, signature, body in inventory
                  if BORROWED.search(signature)]
    while True:
        calls = writer_patterns(by_path, writers)
        discovered = set()
        for path, name, signature, body in candidates:
            site = f"{path}::{name}"
            if site not in writers and any(write.through_parameter for write in
                                           write_sites(signature, body, calls[path])):
                discovered.add(site)
        if not discovered:
            return calls
        writers.update(discovered)


def writer_patterns(by_path, writers):
    qualified = set()
    local = {}
    for path, functions_in_file in by_path.items():
        file = PurePosixPath(path)
        module = file.parent.name if file.stem == 'mod' else file.stem
        local[path] = set()
        for name, _, _ in functions_in_file:
            if f"{path}::{name}" not in writers:
                continue
            local[path].add(re.escape(name))
            qualified.add(re.escape(module + '::' + name))
            # Public names used by callers outside these implementation modules.
            if path == "src/permission/flows.rs" and name in {
                "gate", "gate_flows", "disclosure_gate", "graph_gate", "review_gate",
            }:
                qualified.add(r'(?:permission::)?graph_gate' if name == 'graph_gate' else 'permission::' + name)
            if path == "src/provenance/instruction.rs" and name == "capture":
                qualified.add('provenance::capture_instruction_selection')
    qualified_call = r'\b(?:' + '|'.join(sorted(qualified)) + r')\s*\(' if qualified else r'(?!)'
    patterns = {}
    for path, names in local.items():
        pattern = qualified_call
        if names:
            pattern += r'|(?<![\w:])(?:' + '|'.join(sorted(names)) + r')\s*\('
        patterns[path] = re.compile(pattern)
    return patterns


COMMIT = re.compile(r'\.\s*commit\s*\(|\bTransaction\s*::\s*commit\s*\(', re.I)


def commit_count(body):
    return len(COMMIT.findall(body)) + sum(
        1 for call, sql, _ in sql_statements(body)
        if call[2] == 'execute_batch' and re.match(r'(?:END|COMMIT)\b', sql, re.I))


LOCAL_BINDING = re.compile(r'\blet\s+(?:mut\s+)?(\w+)\s*(?::[^;=]+)?\s*=\s*')
BEGIN_TX = re.compile(r'\w+\s*\.\s*(?:transaction(?:_with_behavior)?|unchecked_transaction)\s*\(')
TX_RESULT = re.compile(r'\s*(?:\?|\.\s*(?:unwrap|expect)\s*\(\s*\))\s*;')


class WriteSite(NamedTuple):
    receiver: str | None
    direct_local: bool
    through_parameter: bool


def write_sites(signature, body, calls):
    """Yield receiver type, direct local write, and write through a parameter."""
    receivers = [(pos, name, True) for pos, name in write_receivers(body)]
    masked = mask(body)
    for call in calls.finditer(masked):
        first = re.match(r'\s*(?:&\s*(?:mut\s+)?)?(\w+)\s*[,)]', masked[call.end():])
        receivers.append((call.start(), first[1] if first else None, False))
    if not receivers:
        return
    parameters = {name: ('mut Connection' if mutable and kind == 'Connection' else kind)
                  for name, mutable, kind in BORROWED.findall(signature)}
    ends = group_ends(masked)
    blocks = [(lo, hi) for lo, hi in ends.items() if masked[lo] == '{']
    bindings = {}
    for closure in re.finditer(r'\|\s*(\w+)\s*:\s*&(?:rusqlite::)?Transaction\s*,[^|]*\|\s*', masked):
        start = closure.end()
        end = ends[start] if masked[start:start+1] == '{' else next_outside(EXPR_DELIMITER, masked, ends, start)
        bindings.setdefault(closure[1], []).append((start, end, 'Transaction'))
    for binding in LOCAL_BINDING.finditer(masked):
        end = min((hi for lo, hi in blocks if lo < binding.start() < hi), default=len(body))
        transaction = BEGIN_TX.match(masked, binding.end())
        kind = None
        if transaction and TX_RESULT.match(masked, ends[transaction.end() - 1] + 1):
            kind = 'Transaction'
        bindings.setdefault(binding[1], []).append((binding.end(), end, kind))
    for pos, name, direct in receivers:
        for lo, hi, kind in reversed(bindings.get(name, ())):
            if lo <= pos < hi:
                yield WriteSite(kind, direct, False)
                break
        else:
            yield WriteSite(parameters.get(name), False, name in parameters)


def pending_write_count(signature, body, calls):
    return commit_count(body) + sum(site.receiver != 'Transaction' for site in write_sites(signature, body, calls))


def writer_role(signature, body, calls):
    sites = list(write_sites(signature, body, calls))
    if sites and (commit_count(body) or any(site.direct_local or site.receiver in (None, 'mut Connection')
                                            for site in sites)):
        return 'owner'
    if any(site.receiver == 'Connection' for site in sites):
        return 'borrower'
    return None
