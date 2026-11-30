"""Observe a committed graph reply, kill its waiting caller, never forward it."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import threading


def main():
    observation, binary, *args = sys.argv[1:]
    child = subprocess.Popen([binary, *args], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, text=True)
    pending = set()
    def forward():
        for line in sys.stdin:
            message = json.loads(line)
            if message.get('params', {}).get('name') == 'an_graph_submit':
                pending.add(message['id'])
            child.stdin.write(line)
            child.stdin.flush()
        child.stdin.close()
    thread = threading.Thread(target=forward, daemon=True)
    thread.start()
    try:
        for line in child.stdout:
            response = json.loads(line)
            if response.get('id') in pending and 'result' in response:
                result = response['result']
                if not result.get('isError'):
                    Path(observation).write_text(json.dumps(result))
                    os.kill(os.getppid(), signal.SIGKILL)
                    return
            print(line, end='', flush=True)
    finally:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


if __name__ == '__main__':
    main()
