"""Stage eight: real instruction authority, model-backed explanation and material receipts."""
import json
from pathlib import Path
import tempfile
import threading
import time
import sqlite3
import base64
from http.server import ThreadingHTTPServer
from model_node_smoke import Backend
from instruction_context import main as context_scenarios
from interaction_history import exercise as history_scenario
from provenance_host import Host, content, endpoint, output, version


def model_scenario(host, server):
    registry = Path(host.env['AN_HOME'])
    registry.mkdir()
    (registry / 'config.json').write_text(json.dumps({'ollama_port': server.server_port}))
    request = host.home / 'request.json'
    request.write_text(json.dumps({'messages': [{'role': 'user', 'content': 'fixture'}]}))
    host.begin(host.call('task', 'new', '--input', request, '--model', 'local', '--model-calls', '1')['task'])
    material = {'kind':'input', 'name':request.name}
    host.provenance('admit-material', material=material)
    source = endpoint('source', 'p7')
    host.provenance('commit', idempotency_key='source', versions=[version('source',
        [content('p7', 'fixture', request.read_bytes())], material=material, file=request.name)])
    seen = host.graph('state')
    instruction = host.graph('instruct', text='Explain the selected text', revision=seen['revision'],
        seen_cursor=seen['cursor'], selection={'blocks':[source]})
    node = {'id':'explain','kind':'model','model':'local',
            'inputs':{'request':{'input':request.name}},'outputs':['result.json']}
    host.submit('explain', [node])
    attempt = host.wait('explain')
    assert server.count == 1
    produced = output('explain', attempt, 'result.json')
    host.provenance('admit-material', material=produced)
    host.provenance('commit', idempotency_key='explanation', reported_participant='local-model:fixture', versions=[{
        **version('explanation', [content('reason', 'answer', b'{"text":"answer"}', source, 'based_on')],
                  kind='report', material=produced, file='result.json'),
        'instruction_cursor':instruction['cursor']}])
    explanation = endpoint('explanation', 'reason')
    inspected = host.provenance('sources', **explanation)
    assert inspected['blocks'][0]['instruction_cursor'] == instruction['cursor']
    assert inspected['blocks'][0]['material']['attempt'] == attempt['id']
    assert inspected['blocks'][0]['reported_participant'] == 'local-model:fixture'
    assert inspected['blocks'][0]['registered_by'] != 'local-model:fixture'
    host.provenance('commit', idempotency_key='consumer', versions=[version('consumer',
        [content('quote', 'answer', source=explanation)])])
    host.submit('exhausted', [{**node, 'id':'exhausted'}])
    deadline = time.monotonic() + 15
    while True:
        state = host.graph('state')['activity']['exhausted']
        if state['status'] == 'failed':
            break
        for pending in host.graph('requests'):
            host.approve(pending['id'])
        if time.monotonic() > deadline:
            raise TimeoutError(state)
        time.sleep(.05)
    assert server.count == 1 and '1/1' in state['error']
    server.shutdown()
    server.server_close()
    # Evidence reads and retained versions do not depend on an available model.
    assert host.provenance('sources', **explanation)['blocks'][0]['content']['text'] == 'answer'
    revision = inspected['blocks'][0]['material']['revision']
    host.graph('finish')
    host.task = None  # finish revoked the turn; cleanup must not reopen a closed task.
    # Internal GC verification, distinct from the public offline-read scenario.
    with sqlite3.connect(registry / 'registry.sqlite3') as db:
        files = json.loads(db.execute("SELECT body FROM objects WHERE kind='revision' AND id=?", [revision]).fetchone()[0])
    assert json.loads(base64.b64decode(files['result.json'])) == {'text':'answer'}
    assert server.count == 1


def main():
    if not __debug__:
        raise SystemExit('Assertions required')
    context_scenarios()
    with tempfile.TemporaryDirectory(prefix='an-interaction-history-') as directory:
        host = Host(Path(directory))
        try:
            history_scenario(host)
        finally:
            host.cleanup()
    with tempfile.TemporaryDirectory(prefix='an-explanation-') as directory, ThreadingHTTPServer(('127.0.0.1',0),Backend) as server:
        server.metadata = {'details':{'format':'gguf'},'model_info':{'general.architecture':'fixture'}}
        server.digest_probe = False
        server.count = 0
        server.drop_next = False
        server.entered = threading.Event()
        server.release = threading.Event()
        server.release.set()
        threading.Thread(target=server.serve_forever,daemon=True).start()
        host = Host(Path(directory))
        try:
            model_scenario(host, server)
        finally:
            try:
                if host.task:
                    host.cleanup()
            finally:
                server.shutdown()
    print('Verified actual model explanation material, fixed citations, exhausted budget and retained versions.')


if __name__ == '__main__':
    main()
