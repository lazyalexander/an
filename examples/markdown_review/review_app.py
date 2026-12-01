"""Local review GUI exposed as one MCP artifact tool; launch with the MCP Python SDK."""
import html
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import secrets
import sys
import time
import webbrowser

from mcp.server.fastmcp import FastMCP

server = FastMCP("markdown-review")


@server.tool()
def choose(an_transfer: dict) -> str:
    """Compare the two drafts in a browser and return the reviewer's selection."""
    drafts = json.loads((Path(an_transfer["input"]) / "candidates.json").read_text())
    path = "/" + secrets.token_urlsafe(32)
    choice = []
    cards = "".join(
        f'<section><h2>{label}</h2><pre>{html.escape(drafts[label])}</pre>'
        f'<button name="choice" value="{label}">Select {label}</button></section>'
        for label in ("A", "B")
    )
    page = ('<!doctype html><meta charset="utf-8"><meta name="viewport" '
            'content="width=device-width,initial-scale=1"><title>Review Markdown</title>'
            '<style>body{font:1rem system-ui;max-width:64rem;margin:auto;padding:1rem}'
            'form{display:flex;flex-wrap:wrap;gap:2rem}section{flex:1 1 18rem}'
            'pre{white-space:pre-wrap}button{padding:.5rem 1rem}</style>'
            f'<h1>Review Markdown</h1><form method="post">{cards}</form>').encode()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path != path:
                return self.send_error(404)
            self.send_response(200)
            self.send_header("Content-Type", "text/html;charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Referrer-Policy", "same-origin")
            self.send_header("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'")
            self.end_headers()
            self.wfile.write(page)

        def do_POST(self):
            if self.path != path or self.headers.get("Origin") != origin:
                return self.send_error(403)
            if self.headers.get("Content-Length") != "8":
                return self.send_error(400)
            body = self.rfile.read(8)
            if body not in (b"choice=A", b"choice=B"):
                return self.send_error(400)
            choice.append(body[-1:].decode())
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.end_headers()
            self.wfile.write(b"Selection recorded. You can close this window.")

    with HTTPServer(("127.0.0.1", 0), Handler) as http:
        http.timeout = 1
        origin = f"http://127.0.0.1:{http.server_port}"
        url = origin + path
        if len(sys.argv) == 2:
            # A local launcher can display this URL in its own browser.
            Path(sys.argv[1]).write_text(url)
        else:
            webbrowser.open(url)
        deadline = time.monotonic() + 210
        while not choice and time.monotonic() < deadline:
            http.handle_request()
    if not choice:
        raise TimeoutError("Review expired")
    Path(an_transfer["output"]).write_text(json.dumps({"choice": choice[0]}))
    return "Selection recorded"


if __name__ == "__main__":
    server.run()
