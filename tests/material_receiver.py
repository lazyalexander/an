"""A recipient persists actual bytes before a deliberately interrupted acknowledgement."""
import base64
import hashlib
import json
import os
from pathlib import Path
import signal
import sys
from mcp_client import Mcp

if not __debug__:
    raise SystemExit('Assertions required')

request = json.load(sys.stdin)
directory = Path(request['directory'])
client = Mcp(request['server'])
try:
    checkpoint = directory / 'receipt.json'
    if not checkpoint.exists():
        payload = client.tool('an_provenance', {'action': 'take-notification', 'payload': {
            'id': request['notice'], 'include_material': True}})
        data = base64.b64decode(payload['material']['base64'], validate=True)
        digest = hashlib.sha256(data).hexdigest()
        assert digest == payload['material']['proof']['sha256']
        with (directory / 'received').open('wb') as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        with checkpoint.open('w') as stream:
            json.dump({'attempt': payload['attempt'], 'sha256': digest}, stream)
            stream.flush()
            os.fsync(stream.fileno())
        client.close()
        os.kill(os.getpid(), signal.SIGKILL)
    receipt = json.loads(checkpoint.read_text())
    assert hashlib.sha256((directory / 'received').read_bytes()).hexdigest() == receipt['sha256']
    result = client.tool('an_provenance', {'action': 'ack-notification', 'payload': {
        **receipt, 'status': 'received'}})
    print(json.dumps(result), flush=True)
finally:
    if client.proc.poll() is None:
        client.close()
