"""Provide an entire selected text set; audit it separately from a one-block report."""
import json
from unittest.mock import patch

from provenance_host import content, endpoint, output, version

PARAGRAPHS = [f"Paragraph {number}: confirmed item {number}." for number in range(1, 8)]
STANDARD = "Standard: compare the selected paragraph with the approved wording."
PRIVATE = "Private recording: excluded from this review."


def fixture_text():
    return "\n".join([*PARAGRAPHS, STANDARD, PRIVATE])


GUEST = """from pathlib import Path
import json, os, sys
root = Path('/input/minutes')
files = sorted(p for p in Path('/input').rglob('*') if p.is_file())
assert files == [root / f'{i}.txt' for i in range(1, 9)], files
assert [p.read_text() for p in files] == json.loads(sys.argv[1])
assert not list(Path('/work').iterdir())
assert not list(Path('/output').iterdir())
assert not any(k in os.environ for k in ['AN_TURN','AN_AGENT_TOKEN','AN_PROVENANCE_TOKEN'])
for file in files:
    try:
        file.write_text('mutation')
    except OSError:
        pass
    else:
        raise AssertionError('Input is writable')
Path('/output/report.txt').write_text(files[6].read_text())
"""


def exercise(host, workspace, template, policy, routes, source_file):
    spool = template['spool']
    refs = [endpoint('stage-six-doc', f'p{i}') for i in range(1, 8)]
    refs.append(endpoint('stage-six-doc', 'standard'))
    private = endpoint('stage-six-doc', 'private')
    initial_report = endpoint('stage-six-original', 'finding')
    report = endpoint('stage-six-review', 'finding')
    fixture_routes = [
        ['input', source_file.name, spool],
        ['preview', f'task-input:{source_file.name}', 'provenance'],
        ['submit_review', initial_report, workspace], ['submit_review', report, workspace],
        *[['block_input', ref, spool] for ref in refs],
        *[['inspect_block', ref, host.task] for ref in refs],
    ]
    policy.write_text(json.dumps(routes + fixture_routes))
    host.call('workspace', 'policy', 'set', workspace, '--file', policy)
    material = {'kind': 'input', 'name': source_file.name}
    host.provenance('admit-material', material=material)
    data = source_file.read_bytes()
    blocks = [content(ref['block'], text, data) for ref, text in zip(refs, [*PARAGRAPHS, STANDARD])]
    blocks.append(content('private', PRIVATE, data))
    host.provenance('commit', idempotency_key='stage-six-input', versions=[
        version('stage-six-doc', blocks, file=source_file.name, material=material)])
    original = dict(id='stage-six-original', kind='run', spool=spool,
        argv=['python3', '-c', "from pathlib import Path; Path('/output/report.txt').write_text(next(Path('/input').rglob('other.txt')).read_text().splitlines()[6])"],
        inputs={'minutes': {'input': source_file.name}}, outputs=['report.txt'])
    host.submit('stage-six-original', [original])
    state = host.wait(original['id'])
    register_report(host, original['id'], state, refs[6])
    token = host.provenance('grant', target=host.task,
        rights=[{'right': 'submit_review', 'source': initial_report}])['token']
    prior = host.provenance('submit-review', token=token, source=initial_report, idempotency_key='stage-six-original')
    snapshot = host.provenance('freeze-execution', cursor=host.graph('state')['cursor'],
                               node=original['id'], sources=refs)
    reader = host.provenance('grant', target=host.task, delegate_snapshot=True,
        rights=[{'right': 'inspect_snapshot', **snapshot}])
    child = host.provenance('delegate-snapshot', token=reader['token'], **snapshot)
    view = host.provenance('read-execution', token=child['token'], **snapshot)
    assert {m['source']['block'] for m in view['materials']} == {ref['block'] for ref in refs}
    assert host.provenance('search-execution', token=child['token'], **snapshot, query=PRIVATE) == {'blocks': []}
    widened = host.provenance('freeze-execution', cursor=view['cursor'], node=original['id'], sources=[*refs, private])
    host.provenance('delegate-snapshot', token=reader['token'], **widened, denied='outside authority')
    host.provenance('delegate-snapshot', token=child['token'], **snapshot, denied='delegation required')
    host.provenance('audit-execution', token=child['token'], **snapshot, denied='Controller required')

    node = {**original, 'id': 'stage-six-review', 'follow_up': prior['id'],
            'argv': ['python3', '-c', GUEST, json.dumps([*PARAGRAPHS, STANDARD])],
            'review_blocks': {'minutes': refs}}
    right = dict(right='provide_review', node=node['id'], follow_up=prior['id'],
                 review_blocks=node['review_blocks'], snapshot=snapshot['snapshot'],
                 preapprove=dict(spool=spool, argv=node['argv'], port='report.txt', source=report))
    for changed in [refs[:-1], [*refs, private], [{**refs[0], 'version': 2}, *refs[1:]]]:
        # A nonexistent version fails ownership/registration before the snapshot comparison.
        host.provenance('grant', target=host.task,
            rights=[{**right, 'review_blocks': {'minutes': changed}}],
            denied='outside authority' if changed[0]['version'] == 2 else 'differ from snapshot')
    with patch.object(host, 'approve', wraps=host.approve) as approvals:
        node['review_grant'] = host.provenance('grant', target=host.task, rights=[right])['grant']
        host.submit('stage-six-review', [node])
        reviewed = host.wait(node['id'])
        register_report(host, node['id'], reviewed, refs[6])
        return_token = host.provenance('grant', target=host.task,
            rights=[{'right': 'submit_review', 'source': report}])['token']
        receipt = host.provenance('submit-review', token=return_token, source=report, idempotency_key='stage-six-final')
        assert host.provenance('submit-review', token=return_token, source=report,
                               idempotency_key='stage-six-final') == receipt
        assert approvals.call_count == 1, approvals.call_args_list
    audit = host.provenance('audit-execution', **snapshot)
    provided, = audit['provisions']
    assert provided['status'] == 'provided' and isinstance(provided['provided_at'], (float, int))
    assert provided['grant'] == node['review_grant']
    assert provided['subject'] == {'attempt': reviewed['id'], 'instance': reviewed['instance'], 'spool': spool}
    assert set(provided['inputs']) == set(reviewed['bindings'])
    for port, binding in reviewed['bindings'].items():
        assert provided['inputs'][port]['revision'] == binding['revision']
        assert provided['inputs'][port]['blocks'] == binding['blocks']
    assert provided['inputs']['minutes']['blocks'] == refs
    assert provided['approval'] == receipt['review_approval']
    read_receipt, = [r for r in audit['receipts'] if r['operation'] == 'read']
    assert read_receipt['actor'] == 'agent:' + child['grant']
    assert {ref['block'] for ref in read_receipt['returned_blocks']} == {ref['block'] for ref in refs}
    edges = host.provenance('sources', **report)['edges']
    assert [edge['source'] for edge in edges if edge['consumer'] == report] == [refs[6]]
    host.provenance('revoke', grant=node['review_grant'])
    assert host.provenance('audit-execution', **snapshot)['provisions'] == [provided]
    host.provenance('submit-review', token=return_token, source=report,
                    idempotency_key='stage-six-final', denied='Inactive delegation')
    assert sum(item['receipt']['id'] == receipt['id'] for item in host.provenance('inbox')['items']) == 1
    host.provenance('revoke', grant=reader['grant'])
    host.provenance('read-execution', token=child['token'], **snapshot, denied='Inactive delegation')
    print('Verified stage six: eight read-only blocks provided, only paragraph seven cited.', flush=True)


def register_report(host, name, state, ref):
    material = output(name, state, 'report.txt')
    host.provenance('admit-material', material=material)
    text = PARAGRAPHS[6]
    host.provenance('commit', idempotency_key=name, versions=[version(name,
        [content('finding', text, text.encode(), ref)], kind='report', file='report.txt', material=material)])
