"""Deterministic, short-lived MCP caller; never receives controller authority."""
import json
import os
import sys
from pathlib import Path
from mcp_client import Mcp


def main():
    request = json.load(sys.stdin)
    if os.environ.get('AN_TURN'):
        raise RuntimeError('Controller credential reached agent')
    client = Mcp(request['server'])
    try:
        directory = request.get('state_dir')
        if directory:
            result = resume(client, Path(directory), request.get('initial'))
            if result['phase'] == 'answered' and request.get('return_server'):
                returning = Mcp(request['return_server'])
                try:
                    path = Path(directory) / 'session.json'
                    state = json.loads(path.read_text())
                    state.setdefault('handin', {'action': 'submit-review', 'payload': {
                        'source': {'artifact': 'report', 'version': 1, 'block': 'finding'},
                        'idempotency_key': 'return-once'}})
                    save(path, state)
                    result['handin'] = returning.tool('an_provenance', state['handin'])
                finally:
                    returning.close()
        else:
            result = client.tool(request['tool'], request['arguments'])
        print(json.dumps({'pid': os.getpid(), 'result': result}), flush=True)
    finally:
        client.close()



def save(path, state):
    temporary = path.with_suffix('.tmp')
    with temporary.open('w') as stream:
        json.dump(state, stream)
        stream.flush()
        os.fsync(stream.fileno())
    temporary.replace(path)


def resume(client, directory, initial):
    path = directory / 'session.json'
    if not path.exists():
        if initial is None:
            raise RuntimeError('Missing durable session')
        graph = client.tool('an_graph_state', {})
        state = {'submit': {**initial['submit'], 'base_revision': graph['revision'],
                 'instruction_cursor': next(e['cursor'] for e in graph['events'] if e['kind'] == 'instruction')},
                 'confirmation': initial['confirmation'], 'cursor': 0}
        save(path, state)
    state = json.loads(path.read_text())
    if 'submission_receipt' not in state:
        state['submission_receipt'] = client.tool('an_graph_submit', state['submit'])
        save(path, state)
    if not state.get('replay_checked'):
        assert client.tool('an_graph_submit', state['submit']) == state['submission_receipt']
        changed = {**state['submit'], 'nodes': [{**state['submit']['nodes'][0], 'title': 'changed'}]}
        try:
            client.tool('an_graph_submit', changed)
        except RuntimeError as error:
            assert 'different content' in str(error)
        else:
            raise AssertionError('Changed replay accepted')
        state['replay_checked'] = True
        save(path, state)
    graph = client.tool('an_graph_state', {'after': state['cursor']})
    reviewed = graph['activity']['review']
    if reviewed['status'] != 'done':
        return {'phase': 'review_pending'}
    if 'attempt' in state and state['attempt'] != reviewed['id']:
        raise RuntimeError('Review attempt changed')
    state['attempt'] = reviewed['id']
    if 'confirmation_request' not in state:
        state['confirmation_request'] = {'base_revision': graph['revision'],
            'instruction_cursor': state['submit']['instruction_cursor'],
            'idempotency_key': 'confirmation-once', 'nodes': [state['confirmation']]}
        save(path, state)
    client.tool('an_graph_submit', state['confirmation_request'])
    conflict = client.tool('an_graph_submit', {**state['confirmation_request'], 'idempotency_key': 'competitor'})
    assert conflict['status'] == 'conflict'
    graph = client.tool('an_graph_state', {'after': state['cursor']})
    surface = graph['activity']['confirmation']
    if surface['status'] != 'done':
        state['cursor'] = graph['cursor']
        save(path, state)
        return {'phase': 'waiting', 'attempt': state['attempt']}
    if not state.get('answered'):
        if not any(e['kind'] == 'responded' and e['data']['request'] == surface['id'] for e in graph['events']):
            raise RuntimeError('Answer absent from persisted cursor')
        state['answered'] = True
        state['cursor'] = graph['cursor']
        save(path, state)
    return {'phase': 'answered', 'attempt': state['attempt'], 'receipt': state['submission_receipt']}


if __name__ == '__main__':
    main()
