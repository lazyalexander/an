"""A downstream tool that records receipt, then disconnects without a result."""
import json
from pathlib import Path
import sys

for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    if method == 'initialize':
        result = {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}},
                  'serverInfo': {'name': 'unknown-peer', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'send', 'description': 'Count one delivery',
                            'inputSchema': {'type': 'object', 'properties': {}}}]}
    elif method == 'tools/call':
        with Path(sys.argv[1]).open('a') as stream:
            stream.write('received\n')
            stream.flush()
        break
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
