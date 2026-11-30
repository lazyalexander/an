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
    source.write_text('Proposed Friday\nRequire confirmation')
    host.begin(host.call('task', 'new', *selector, '--input', source)['task'])
    agent_token = host.call('permission', 'delegate', '--task', host.task)['agent_token']
    server = {'command': str(ROOT / 'target/debug/an'), 'args': ['mcp', '--task', host.task],
              'env': {'AN_HOME': host.env['AN_HOME'], 'AN_AGENT_TOKEN': agent_token}}
    pids = []
    session = host.home / 'harness'
    session.mkdir()
    def agent(initial=None, *, drop=False, token=None):
        selected = server
        if drop:
            selected = {**server, 'command': sys.executable,
                'args': [str(ROOT / 'tests/harness_drop_proxy.py'),
                         str(host.home / 'observed.json'), server['command'], *server['args']]}
        payload = {'server': selected, 'state_dir': str(session)}
        if initial is not None:
            payload['initial'] = initial
        if token:
            payload['return_server'] = {**server, 'env': {
                'AN_HOME': host.env['AN_HOME'], 'AN_PROVENANCE_TOKEN': token}}
        env = {k: v for k, v in os.environ.items() if not k.startswith('AN_')}
        call = subprocess.run([sys.executable, str(ROOT / 'tests/harness_agent.py')],
            input=json.dumps(payload), capture_output=True, text=True, env=env, timeout=120)
        if drop:
            assert call.returncode == -9 and call.stdout == '', call
            assert 'submission_receipt' not in json.loads((session / 'session.json').read_text())
            return
        if call.returncode:
            raise RuntimeError(call.stderr)
        reply = json.loads(call.stdout)
        pids.append(reply['pid'])
        return reply['result']
    host.graph('instruct', text='Review Friday and ask for confirmation', revision=0)
    state = host.graph('state')
    cursor = next(e['cursor'] for e in state['events'] if e['kind'] == 'instruction')
    guest = """from pathlib import Path
import os
files = sorted(p for p in Path('/input').rglob('*') if p.is_file())
assert [p.name for p in files] == ['minutes.txt']
assert files[0].read_text().splitlines() == ['Proposed Friday', 'Require confirmation']
assert not any(k in os.environ for k in ['AN_TURN', 'AN_AGENT_TOKEN', 'AN_PROVENANCE_TOKEN'])
assert not list(Path('/work').iterdir())
for p in files:
    try:
        p.write_text('changed')
    except OSError:
        pass
    else:
        raise AssertionError('Writable input')
Path('/output/report.txt').write_text(files[0].read_text().splitlines()[0])
"""
    node = {'id': 'review', 'kind': 'run', 'spool': spool,
            'argv': ['python3', '-c', guest], 'inputs': {'minutes': {'input': source.name}},
            'outputs': ['report.txt']}
    confirmation = {'id': 'confirmation', 'kind': 'surface', 'panel': 'confirm-release',
        'spool': formatter, 'inputs': {'doc': {'node': 'review', 'port': 'report.txt'}},
        'outputs': ['response']}
    agent({'submit': {'idempotency_key': 'review-once', 'nodes': [node]},
           'confirmation': confirmation}, drop=True)
    # No request, cursor, attempt or report arguments are passed to replacements.
    del node, confirmation, state, cursor
    checkpoint = session / 'session.json'
    checkpoint.rename(session / 'hidden.json')
    try:
        try:
            agent()
        except RuntimeError as error:
            assert 'Missing durable session' in str(error)
        else:
            raise AssertionError('Replacement recovered without its checkpoint')
    finally:
        (session / 'hidden.json').rename(checkpoint)
    reviewed = host.wait('review')
    deadline = time.monotonic() + 60
    while True:
        result = agent()
        for permission in host.graph('requests'):
            host.approve(permission['id'])
        current = host.graph('state')
        surface = current['activity'].get('confirmation', {})
        if result['phase'] == 'waiting' and surface.get('status') == 'waiting':
            break
        if time.monotonic() > deadline:
            raise TimeoutError(result)
        time.sleep(.1)
    observed = json.loads((host.home / 'observed.json').read_text())
    durable = json.loads((session / 'session.json').read_text())
    assert durable['submission_receipt'] == json.loads(observed['content'][0]['text'])
    host.graph('viewed', node='confirmation', request=surface['id'])
    host.graph('respond', node='confirmation', request=surface['id'], value={'confirmed': True})
    resumed = agent()
    assert resumed['phase'] == 'answered' and resumed['attempt'] == reviewed['id']
    mat = output('review', reviewed, 'report.txt')
    host.provenance('admit-material', material=mat)
    host.provenance('commit', idempotency_key='report', reported_participant='harness-reviewer',
        versions=[version('report', [content('finding', 'Proposed Friday', b'Proposed Friday')],
                          kind='report', file='report.txt', material=mat)])
    ref = endpoint('report', 'finding')
    grant = host.provenance('grant', target=host.task, rights=[{'right': 'submit_review', 'source': ref}])
    receipt = agent(token=grant['token'])['handin']
    assert agent(token=grant['token'])['handin'] == receipt
    assert receipt['attempt'] == reviewed['id']
    assert receipt['sender'] == 'agent:' + grant['grant']
    assert sum(i['receipt']['id'] == receipt['id'] for i in host.provenance('inbox')['items']) == 1
    projected = host.provenance('sources', **ref)['blocks'][0]
    assert projected['reported_participant'] == 'harness-reviewer'
    assert projected['registered_by'] != 'harness-reviewer'
    host.call('permission', 'end', '--task', host.task)
    try:
        agent()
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
