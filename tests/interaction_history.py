"""Offline delivery inspection and historical human controls through fresh CLI hosts."""
import hashlib
import time

from provenance_host import content, endpoint, output, version


def waiting(host, node):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        state = host.graph('state')
        activity = state['activity'][node]
        if activity['status'] == 'waiting':
            return state
        assert activity['status'] in ('queued', 'permission_required'), activity
        for request in host.graph('requests'):
            host.approve(request['id'])
        time.sleep(.05)
    raise TimeoutError(node)


def exercise(host):
    spool = host.call('register', 'an-minutes-organize:provenance')
    panel = host.call('register', 'an-minutes-format:confirmation')
    role = ['--harness', 'headless', '--session', 'interaction']
    host.call('workspace', 'create', '--spool', spool, '--spool', panel, *role)
    draft = host.home / 'draft.txt'
    data = b'Proposed Friday'
    draft.write_bytes(data)
    host.begin(host.call('task', 'new', *role, '--input', draft)['task'])
    host.submit('review', [{'id':'review', 'kind':'run', 'spool':spool,
        'argv':['python3', '-c', "from pathlib import Path; Path('/output/report.txt').write_bytes(next(Path('/input').rglob('draft.txt')).read_bytes())"],
        'inputs':{'minutes':{'input':draft.name}}, 'outputs':['report.txt']}])
    reviewed = host.wait('review')
    material = output('review', reviewed, 'report.txt')
    host.provenance('admit-material', material=material)
    host.provenance('commit', idempotency_key='report', versions=[version('report',
        [content('p7', data.decode(), data)], kind='report', material=material, file='report.txt')])
    source = endpoint('report', 'p7')
    position = host.graph('state')
    snapshot = host.provenance('freeze-execution', cursor=position['cursor'], node='review', source=source)
    reader = host.provenance('grant', target=host.task,
        rights=[{'right':'inspect_snapshot', **snapshot}])
    host.submit('publish', [{'id':'published', 'kind':'delivery', 'outputs':[],
        'inputs':{'report':{'node':'review', 'port':'report.txt'}},
        'versions':{'report':{'artifact':'report', 'version':1}}}])
    delivery = host.wait('published')['delivery']
    # No agent or model service is running. Every Host call starts a fresh An process.
    destination = host.home / 'export'
    host.call('export', delivery, destination, '--task', host.task)
    assert hashlib.sha256((destination / 'report/report.txt').read_bytes()).digest() == hashlib.sha256(data).digest()
    trace = host.provenance('sources', delivery=delivery, binding='report', block='p7')
    assert trace['blocks'][0]['material']['attempt'] == reviewed['id']
    assert host.provenance('read-execution', token=reader['token'], **snapshot)['text'] == data.decode()
    host.provenance('revoke', grant=reader['grant'])
    host.provenance('read-execution', token=reader['token'], **snapshot, denied='Inactive delegation')
    assert host.provenance('sources', **source)['blocks'][0]['content']['text'] == data.decode()

    old = host.provenance('history', cursor=position['cursor'])
    assert old['nodes']['review']['node']['spool'] == spool
    surface = {'id':'confirm', 'kind':'surface', 'panel':'confirm-release', 'spool':panel,
        'inputs':{'doc':{'node':'review', 'port':'report.txt'}}, 'outputs':['response']}
    host.submit('confirmation', [surface])
    before = waiting(host, 'confirm')
    instruction = host.graph('instruct', text='同意，发吧', revision=before['revision'],
        seen_cursor=before['cursor'])
    unchanged = host.graph('state')['activity']['confirm']
    assert unchanged['status'] == 'waiting' and 'response' not in unchanged
    assert host.provenance('notifications')['notifications'] == []
    request = unchanged['id']
    host.graph('viewed', node='confirm', request=request)
    host.graph('respond', node='confirm', request=request, value={'confirmed':True})
    after = host.graph('state')
    assert before['revision'] == after['revision']
    assert host.provenance('history', cursor=position['cursor']) == old
    assert 'confirm' not in old['nodes']
    earlier = host.provenance('history', cursor=before['cursor'])['nodes']['confirm']['activity']
    later = host.provenance('history', cursor=after['cursor'])['nodes']['confirm']['activity']
    assert earlier['status'] == 'waiting' and later['status'] == 'done'
    assert earlier['bindings'] == later['bindings'] and later['response'] == {'confirmed':True}
    assert host.provenance('read-instruction', cursor=instruction['cursor'])['instruction']['text'] == '同意，发吧'

    host.submit('next-confirmation', [{**surface, 'id':'next'}])
    pending = waiting(host, 'next')
    recorded = host.graph('instruct', text='同意，发吧', revision=pending['revision'], seen_cursor=pending['cursor'])
    host.call('graph', '--task', host.task, 'control', body={'action':'stop'})
    stopped = host.graph('state')
    assert stopped['activity']['next']['status'] == 'cancelled'
    assert 'response' not in stopped['activity']['next']
    assert host.provenance('notifications')['notifications'] == []
    assert host.provenance('read-instruction', cursor=recorded['cursor'])['instruction']['text'] == '同意，发吧'
    print('Verified offline file digest, revoked evidence, same-revision historical answers and direct stop.')
