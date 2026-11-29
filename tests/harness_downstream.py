"""Unknown downstream effects are observable and never replayed on reconnect."""
import sys
from mcp_client import Mcp
from provenance_host import ROOT


def exercise(host):
    count = host.home / 'downstream-count'
    host.call('server', 'register', 'peer', '--', sys.executable,
              ROOT / 'tests/harness_peer.py', count)
    host.begin(host.call('task', 'new', '--allow-tool', 'peer/send')['task'])
    token = host.call('permission', 'delegate', '--task', host.task)['agent_token']
    config = {'command': str(ROOT / 'target/debug/an'), 'args': ['mcp', '--task', host.task],
              'env': {'AN_HOME': host.env['AN_HOME'], 'AN_TURN': '', 'AN_AGENT_TOKEN': token}}
    client = Mcp(config)
    try:
        name, = [name for name in client.tools() if name.startswith('d_peer_send_')]
        request = client.tool(name, {})
        host.approve(request['request_id'])
        try:
            client.tool(name, {'_an_request_id': request['request_id']})
        except RuntimeError as error:
            assert 'unknown' in str(error), error
        else:
            raise AssertionError('Disconnected effect reported success')
        first = client.tool('an_state', {})['calls']
        assert len(first) == 1 and first[0]['status'] == 'unknown', first
    finally:
        client.close()
    client = Mcp(config)
    try:
        assert client.tool('an_state', {})['calls'] == first
        try:
            client.tool(name, {'_an_request_id': request['request_id']})
        except RuntimeError:
            pass
        else:
            raise AssertionError('Consumed approval was replayed')
        assert count.read_text().splitlines() == ['received']
    finally:
        client.close()
    print('Verified downstream unknown result survives MCP reconnect without replay.')
