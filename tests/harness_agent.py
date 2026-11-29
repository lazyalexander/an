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
        result = client.tool(request['tool'], request['arguments'])
        # This is the transport observation, deliberately not the caller receipt.
        if request.get('discard'):
            Path(request['observation']).write_text(json.dumps(result))
        else:
            print(json.dumps({'pid': os.getpid(), 'result': result}), flush=True)
    finally:
        client.close()


if __name__ == '__main__':
    main()
