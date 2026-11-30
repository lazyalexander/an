"""Exercise issued instruction authority over independent, live MCP connections."""
import tempfile
import sys
import hashlib
import json
import os
import subprocess
from pathlib import Path
from mcp_client import Mcp
from provenance_host import Host, ROOT, content, version


def exercise(host):
    host.call('server', 'register', 'unused', '--', sys.executable, ROOT / 'tests/harness_peer.py', host.home / 'unused-count')
    draft = host.home / 'draft.txt'
    draft.write_text('Send the draft\nUnindexed file content')
    host.begin(host.call('task', 'new', '--allow-tool', 'unused/send', '--input', draft)['task'])
    host.provenance('commit', idempotency_key='document',
                    versions=[version('document', [content('p7', 'Proposed Friday')])])
    seen = host.graph('state')
    selected = {'artifact': 'document', 'version': 1, 'block': 'p7'}
    instruction = host.graph('instruct', text='Explain this paragraph', revision=seen['revision'],
                             seen_cursor=seen['cursor'], selection={'blocks': [selected]})
    lookup = {'action': 'read-instruction', 'payload': {'cursor': instruction['cursor']}}
    read = {'right': 'read', 'artifact': 'document', 'version': 1}
    inspect = {'right': 'read_instruction', 'cursor': instruction['cursor']}

    def connect(grant):
        return Mcp({'command': str(ROOT / 'target/debug/an'), 'args': ['mcp', '--task', host.task],
                    'env': {'AN_HOME': host.env['AN_HOME'], 'AN_TURN': '',
                            'AN_AGENT_TOKEN': '', 'AN_PROVENANCE_TOKEN': grant['token']}})

    def denied(client, reason):
        try:
            client.tool('an_provenance', lookup)
        except RuntimeError as error:
            assert reason in str(error), error
        else:
            raise AssertionError('Instruction authority bypassed')

    for rights in [[read], [inspect]]:
        grant = host.provenance('grant', target=host.task, rights=rights)
        client = connect(grant)
        try:
            denied(client, 'outside authority')
        finally:
            client.close()
    grant = host.provenance('grant', target=host.task, rights=[inspect, read])
    other = Host(host.home)
    try:
        other.begin(other.call('task', 'new', '--model', 'local', '--model-calls', '0')['task'])
        other.provenance('read-instruction', token=grant['token'],
                         cursor=instruction['cursor'], denied='Inactive delegation')
    finally:
        other.cleanup()
    client = connect(grant)
    try:
        result = client.tool('an_provenance', lookup)
        assert result['selection']['blocks'] == [selected]
        host.provenance('commit', idempotency_key='revision-two',
            versions=[version('document', [content('date', 'Confirmed Monday'),
                                          content('owner', 'Owner confirmation required')], expected=1)])
        assert client.tool('an_provenance', lookup) == result
        host.provenance('revoke', grant=grant['grant'])
        denied(client, 'Inactive delegation')
    finally:
        client.close()
    grant = host.provenance('grant', target=host.task, rights=[inspect, read])
    client = connect(grant)
    try:
        host.call('permission', 'end', '--task', host.task)
        host.begin(host.task)
        denied(client, 'Inactive delegation')
    finally:
        client.close()
    plain = host.graph('instruct', text='Unselected instruction', revision=host.graph('state')['revision'])
    assert host.provenance('read-instruction', cursor=plain['cursor'])['selection'] is None
    assert host.provenance('notifications')['notifications'] == []
    assert not (host.home / 'unused-count').exists()
    material = {'kind': 'input', 'name': draft.name}
    host.provenance('admit-material', material=material)
    host.provenance('commit', idempotency_key='publication',
        versions=[version('publication', [content('proposal', 'Send the draft', draft.read_bytes())], kind='decision', material=material, file=draft.name)])
    receiver = host.provenance('grant', target=host.task,
        rights=[{'right': 'receive_notice', 'artifact': 'publication', 'version': 1},
                {'right': 'read_material', 'artifact': 'publication', 'version': 1},
                {'right': 'read', 'artifact': 'publication', 'version': 1}])
    position = host.graph('state')
    addressed = host.graph('instruct', text='Explain and prepare this for the recipient',
        revision=position['revision'], seen_cursor=position['cursor'],
        recipient=receiver['grant'], selection={'blocks': [selected]})
    context = host.provenance('read-instruction', cursor=addressed['cursor'])
    assert context['selection']['recipient'] == {
        'grant': receiver['grant'], 'artifact': 'publication', 'version': 1}
    incomplete = host.provenance('grant', target=host.task, rights=[read,
        {'right':'read_instruction', 'cursor':addressed['cursor']}])
    host.provenance('read-instruction', token=incomplete['token'], cursor=addressed['cursor'],
        denied='outside authority')
    assert 'selection' not in next(e for e in host.graph('state')['events']
        if e['cursor'] == addressed['cursor'])['data']
    host.provenance('commit', idempotency_key='explanation', versions=[
        {**version('explanation', [content('reason', 'Friday remains a proposal', source=selected,
                                         relation='based_on')], kind='report'),
         'instruction_cursor': addressed['cursor']}])
    explanation = {'artifact': 'explanation', 'version': 1, 'block': 'reason'}
    assert host.provenance('sources', **explanation)['blocks'][0]['instruction_cursor'] == addressed['cursor']
    host.provenance('commit', idempotency_key='explanation-two', versions=[
        {**version('explanation', [content('reason', 'Require explicit confirmation', source=selected,
                                         relation='based_on')], kind='report', expected=1),
         'instruction_cursor': addressed['cursor']}])
    host.provenance('commit', idempotency_key='reuse-explanation', versions=[
        version('consumer', [content('quote', 'Friday remains a proposal', source=explanation)])])
    sender = host.provenance('grant', target=host.task, rights=[
        {'right':'decide', 'artifact':'publication', 'version':1},
        {'right':'notify', 'artifact':'publication', 'version':1, 'recipient':receiver['grant']}])
    alternate = host.provenance('grant', target=host.task,
        rights=[{'right':'receive_notice', 'artifact':'publication', 'version':1}])
    host.provenance('decide', token=sender['token'], artifact='publication', version=1,
        seen_cursor=host.graph('state')['cursor'], choice='accept', notify_grant=alternate['grant'],
        idempotency_key='changed-recipient', denied='outside authority')
    host.provenance('commit', idempotency_key='publication-two', versions=[
        version('publication', [content('proposal', 'A different draft')], kind='decision', expected=1)])
    host.provenance('decide', token=sender['token'], artifact='publication', version=2,
        seen_cursor=host.graph('state')['cursor'], choice='accept', notify_grant=receiver['grant'],
        idempotency_key='changed-version', denied='outside authority')
    assert host.provenance('notifications')['notifications'] == []
    assert host.provenance('read-instruction', cursor=addressed['cursor']) == context
    host.provenance('decide', token=sender['token'], artifact='publication', version=1,
        seen_cursor=host.graph('state')['cursor'], choice='accept', notify_grant=receiver['grant'],
        idempotency_key='send-publication')
    notices = host.provenance('notifications', token=receiver['token'])['notifications']
    notice, = notices
    receiver_directory = host.home / 'receiver'
    receiver_directory.mkdir()
    connection = {'command': str(ROOT / 'target/debug/an'), 'args': ['mcp', '--task', host.task],
        'env': {'AN_HOME': host.env['AN_HOME'], 'AN_AGENT_TOKEN': '', 'AN_TURN': '',
                'AN_PROVENANCE_TOKEN': receiver['token']}}
    def receive(first):
        request = {'directory': str(receiver_directory), 'server': connection}
        if first:
            request['notice'] = notice['id']
        return subprocess.run([sys.executable, str(ROOT / 'tests/material_receiver.py')],
            input=json.dumps(request), capture_output=True, text=True, timeout=30,
            env={k:v for k,v in os.environ.items() if not k.startswith('AN_')})
    interrupted = receive(True)
    assert interrupted.returncode == -9 and interrupted.stdout == '', interrupted
    digest = hashlib.sha256(draft.read_bytes()).hexdigest()
    attempts = host.provenance('notifications', token=receiver['token'])['notifications'][0]['attempts']
    assert len(attempts) == 1 and attempts[0]['status'] == 'unknown'
    host.provenance('ack-notification', token=receiver['token'], attempt=attempts[0]['id'],
        status='received', sha256='incorrect', denied='digest mismatch')
    resumed = receive(False)
    assert resumed.returncode == 0, resumed.stderr
    acknowledged = json.loads(resumed.stdout)
    assert acknowledged['material_receipt']['sha256'] == digest
    assert len(host.provenance('notifications', token=receiver['token'])['notifications'][0]['attempts']) == 1
    sender_attempt = host.provenance('notifications', token=sender['token'])['notifications'][0]['attempts'][0]
    assert sender_attempt['status'] == 'received' and 'material_receipt' not in sender_attempt
    assert host.provenance('notifications')['notifications'][0]['attempts'][0]['material_receipt']['sha256'] == digest
    host.provenance('take-notification', token=receiver['token'], id=notice['id'],
                    include_material=True, denied='Explicit retry')
    # Existing block-reading and notification credentials must not gain raw file access.
    host.provenance('commit', idempotency_key='notice-only', versions=[version('notice-only',
        [content('proposal', 'Send the draft', draft.read_bytes())], kind='decision', material=material, file=draft.name)])
    limited = host.provenance('grant', target=host.task, rights=[
        {'right':'receive_notice', 'artifact':'notice-only', 'version':1},
        {'right':'read', 'artifact':'notice-only', 'version':1}])
    limited_notice = host.provenance('decide', artifact='notice-only', version=1,
        seen_cursor=host.graph('state')['cursor'], choice='accept', notify_grant=limited['grant'],
        idempotency_key='metadata-notice')['notification']['id']
    host.provenance('take-notification', token=limited['token'], id=limited_notice,
        include_material=True, denied='outside authority')
    assert host.provenance('notifications', token=limited['token'])['notifications'][0]['attempts'] == []
    legacy = host.provenance('take-notification', token=limited['token'], id=limited_notice)
    assert 'material' not in legacy
    host.provenance('revoke', grant=receiver['grant'])
    assert host.provenance('read-instruction', cursor=addressed['cursor']) == context
    host.call('graph', '--task', host.task, 'instruct', body={
        'text': 'Reuse revoked receiver', 'revision': position['revision'],
        'seen_cursor': position['cursor'], 'recipient': receiver['grant']}, denied='Inactive delegation')
    print('Verified real instruction grants, required material rights, frozen selection, live revocation and turn expiry.')


def main():
    if not __debug__:
        raise SystemExit('Assertions required')
    with tempfile.TemporaryDirectory(prefix='an-instruction-') as directory:
        host = Host(Path(directory))
        try:
            exercise(host)
        finally:
            if host.task:
                try:
                    host.cleanup()
                except BaseException:
                    host.call('permission', 'end', '--task', host.task)
                    raise


if __name__ == '__main__':
    main()
