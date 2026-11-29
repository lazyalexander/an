"""Real process reconnects preserve graph attempts, answers, and one hand-in."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from harness_downstream import exercise as downstream
from provenance_host import Host, ROOT, content, endpoint, output, version


def exercise(host):
    spool = host.call('register', 'an-minutes-organize:provenance')
    formatter = host.call('register', 'an-minutes-format:confirmation')
    selector = ['--harness', 'headless', '--session', 'recovery']
    workspace = host.call('workspace', 'create', '--spool', spool, '--spool', formatter, *selector)['workspace']
    source = host.home / 'minutes.txt'
    source.write_text('Proposed Friday')
    standard = host.home / 'standard.txt'
    standard.write_text('Require confirmation')
    host.begin(host.call('task', 'new', *selector, '--input', source, '--input', standard)['task'])
    agent_token = host.call('permission', 'delegate', '--task', host.task)['agent_token']
    server = {'command': str(ROOT / 'target/debug/an'), 'args': ['mcp', '--task', host.task],
              'env': {'AN_HOME': host.env['AN_HOME'], 'AN_AGENT_TOKEN': agent_token}}
    pids = []
    def agent(tool, args, *, discard=False, token=None):
        selected = server
        if token:
            selected = {**server, 'env': {'AN_HOME': host.env['AN_HOME'], 'AN_PROVENANCE_TOKEN': token}}
        env = {k: v for k, v in os.environ.items() if not k.startswith('AN_')}
        call = subprocess.run([sys.executable, str(ROOT / 'tests/harness_agent.py')],
            input=json.dumps({'server': selected, 'tool': tool, 'arguments': args,
                             'discard': discard, 'observation': str(host.home / 'observed.json')}),
            capture_output=True, text=True, env=env, timeout=120)
        if call.returncode:
            raise RuntimeError(call.stderr)
        if discard:
            assert call.stdout == ''
            return None
        reply = json.loads(call.stdout)
        pids.append(reply['pid'])
        return reply['result']
    host.graph('instruct', text='Review Friday and ask for confirmation', revision=0)
    state = host.graph('state')
    cursor = next(e['cursor'] for e in state['events'] if e['kind'] == 'instruction')
    guest = """from pathlib import Path
import os
files = sorted(p for p in Path('/input').rglob('*') if p.is_file())
assert sorted(p.name for p in files) == ['minutes.txt', 'standard.txt']
assert sorted(p.read_text() for p in files) == ['Proposed Friday', 'Require confirmation']
assert not any(k in os.environ for k in ['AN_TURN', 'AN_AGENT_TOKEN', 'AN_PROVENANCE_TOKEN'])
assert not list(Path('/work').iterdir())
for p in files:
    try:
        p.write_text('changed')
    except OSError:
        pass
    else:
        raise AssertionError('Writable input')
Path('/output/report.txt').write_text(next(p for p in files if p.name == 'minutes.txt').read_text())
"""
    node = {'id': 'review', 'kind': 'run', 'spool': spool,
            'argv': ['python3', '-c', guest], 'inputs': {'minutes': {'input': source.name}, 'standard': {'input': standard.name}},
            'outputs': ['report.txt']}
    submit = {'base_revision': state['revision'], 'instruction_cursor': cursor,
              'idempotency_key': 'review-once', 'nodes': [node]}
    agent('an_graph_submit', submit, discard=True)
    original = json.loads((host.home / 'observed.json').read_text())
    assert agent('an_graph_submit', submit) == original
    try:
        agent('an_graph_submit', {**submit, 'nodes': [{**node, 'title': 'changed'}]})
    except RuntimeError as error:
        assert 'different content' in str(error)
    else:
        raise AssertionError('Changed replay was accepted')
    reviewed = host.wait('review')
    assert agent('an_graph_submit', submit) == original
    assert host.graph('state')['activity']['review']['id'] == reviewed['id']
    confirmation = {'id': 'confirmation', 'kind': 'surface', 'panel': 'confirm-release',
        'spool': formatter, 'inputs': {'doc': {'node': 'review', 'port': 'report.txt'}},
        'outputs': ['response']}
    request = {'base_revision': host.graph('state')['revision'], 'instruction_cursor': cursor,
               'idempotency_key': 'confirmation-once', 'nodes': [confirmation]}
    agent('an_graph_submit', request)
    competitor = agent('an_graph_submit', {**request, 'idempotency_key': 'competitor'})
    assert competitor['status'] == 'conflict'
    deadline = time.monotonic() + 30
    while True:
        current = host.graph('state')
        for permission in host.graph('requests'):
            host.approve(permission['id'])
        surface = current['activity']['confirmation']
        if surface['status'] == 'waiting':
            break
        if time.monotonic() > deadline:
            raise TimeoutError(surface)
        time.sleep(.1)
    # The prior caller is gone. Persist only the processed cursor, never credentials.
    checkpoint = host.home / 'processed.json'
    checkpoint.write_text(json.dumps({'cursor': current['cursor'], 'attempt': reviewed['id']}))
    host.graph('viewed', node='confirmation', request=surface['id'])
    host.graph('respond', node='confirmation', request=surface['id'], value={'confirmed': True})
    resumed = agent('an_graph_state', {'after': json.loads(checkpoint.read_text())['cursor']})
    assert any(e['kind'] == 'responded' for e in resumed['events'])
    assert resumed['activity']['review']['id'] == reviewed['id']
    mat = output('review', reviewed, 'report.txt')
    host.provenance('admit-material', material=mat)
    host.provenance('commit', idempotency_key='report', reported_participant='harness-reviewer',
        versions=[version('report', [content('finding', 'Proposed Friday', b'Proposed Friday')],
                          kind='report', file='report.txt', material=mat)])
    ref = endpoint('report', 'finding')
    grant = host.provenance('grant', target=host.task, rights=[{'right': 'submit_review', 'source': ref}])
    handin = {'action': 'submit-review', 'payload': {'source': ref, 'idempotency_key': 'return-once'}}
    receipt = agent('an_provenance', handin, token=grant['token'])
    assert agent('an_provenance', handin, token=grant['token']) == receipt
    assert receipt['attempt'] == reviewed['id']
    assert sum(i['receipt']['id'] == receipt['id'] for i in host.provenance('inbox')['items']) == 1
    projected = host.provenance('sources', **ref)['blocks'][0]
    assert projected['reported_participant'] == 'harness-reviewer'
    assert projected['registered_by'] != 'harness-reviewer'
    host.call('permission', 'end', '--task', host.task)
    try:
        agent('an_graph_state', {})
    except RuntimeError:
        pass
    else:
        raise AssertionError('Old agent credential survived turn end')
    host.begin(host.task)
    assert len(pids) == len(set(pids))
    print('Verified process reconnects, discarded submission response, conflict, offline answer and unique hand-in.')


def main():
    if not __debug__:
        raise SystemExit('Run with assertions enabled')
    for scenario in (exercise, downstream):
        run_scenario(scenario)


def run_scenario(scenario):
    with tempfile.TemporaryDirectory(prefix='an-harness-') as folder:
        host = Host(Path(folder))
        try:
            scenario(host)
        finally:
            if host.task:
                try:
                    host.cleanup()
                except BaseException:
                    host.call('permission', 'end', '--task', host.task)
                    raise


if __name__ == '__main__':
    main()
