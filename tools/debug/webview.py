"""Open a game in the Android development launcher through its page's DevTools socket.

Debug builds let `adb forward` reach the WebView, so this calls the launcher's
own commands and routes and the app needs no hook for it.
Tests: python -m unittest discover -s tools/debug -p 'test_*.py'
"""
from __future__ import annotations

import base64
import json
import os
from pathlib import PurePosixPath
import socket
import struct
import urllib.request

# Adds the executable once; the launcher returns the entry it already has.
ADD = '''(async (folder, exe) => {
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke || document.readyState !== 'complete') return {waiting: true};
  const found = await invoke('library_inspect', {folder});
  const match = found.exes.find((e) => e.path.toLowerCase() === exe.toLowerCase());
  if (!match) return {error: `no Windows executable ${exe} in ${folder}`};
  const game = await invoke('library_add', {folder, exe: match.path, codepage: match.codepage, title: found.title});
  return {id: game.id};
})(%s, %s)'''
# The launcher opens the screen its location hash names when it loads.
OPEN = '''(() => {
  history.replaceState(null, '', '#/launch/' + encodeURIComponent(%s));
  setTimeout(() => location.reload());
})()'''


class Page:
    """A DevTools connection to the page behind a forwarded local port."""

    def __init__(self, port, timeout=8):
        with urllib.request.urlopen(f'http://127.0.0.1:{port}/json/list', timeout=timeout) as reply:
            pages = [target for target in json.load(reply) if target.get('type') == 'page']
        if not pages:
            raise ConnectionError('Waiting for the launcher page')
        path = '/' + pages[0]['webSocketDebuggerUrl'].split('/', 3)[3]
        self.sock = socket.create_connection(('127.0.0.1', port), timeout=timeout)
        self.reader = self.sock.makefile('rb')
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall((f'GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n'
                           f'Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n'
                           'Sec-WebSocket-Version: 13\r\n\r\n').encode())
        status = self.reader.readline()
        while self.reader.readline().strip():
            pass
        if b' 101 ' not in status:
            self.close()
            raise ConnectionError(f'DevTools refused the connection: {status.decode(errors="replace").strip()}')

    def close(self):
        self.reader.close()
        self.sock.close()

    def send(self, opcode, data):
        size = len(data)
        head = bytes([0x80 | opcode])
        if size < 126:
            head += bytes([0x80 | size])
        elif size < 1 << 16:
            head += struct.pack('>BH', 0x80 | 126, size)
        else:
            head += struct.pack('>BQ', 0x80 | 127, size)
        mask = os.urandom(4)
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def exactly(self, size):
        data = self.reader.read(size)
        if len(data) != size:
            raise ConnectionError('The launcher page closed')
        return data

    def message(self):
        data = b''
        while True:
            first, size = self.exactly(2)
            if size == 126:
                size, = struct.unpack('>H', self.exactly(2))
            elif size == 127:
                size, = struct.unpack('>Q', self.exactly(8))
            part = self.exactly(size)
            opcode = first & 15
            if opcode == 8:
                raise ConnectionError('The launcher page closed')
            if opcode == 9:
                self.send(10, part)
            elif opcode < 3:
                data += part
                if first & 0x80:
                    return json.loads(data)

    def evaluate(self, expression):
        self.send(1, json.dumps({'id': 1, 'method': 'Runtime.evaluate', 'params': {
            'expression': expression, 'awaitPromise': True, 'returnByValue': True}}).encode())
        while (reply := self.message()).get('id') != 1:
            pass
        if 'error' in reply:
            raise ConnectionError(reply['error']['message'])
        result = reply['result']
        if 'exceptionDetails' in result:
            thrown = result['result']
            raise ValueError(str(thrown.get('value') or thrown.get('description')))
        return result['result'].get('value')


def open_game(port, exe, timeout=8):
    """Whether the launcher could take the request yet. Raises ValueError when it refuses."""
    path = PurePosixPath(exe)
    page = Page(port, timeout)
    try:
        added = page.evaluate(ADD % (json.dumps(str(path.parent)), json.dumps(path.name)))
        if added.get('waiting'):
            return False
        if 'error' in added:
            raise ValueError(added['error'])
        page.evaluate(OPEN % json.dumps(added['id']))
        return True
    finally:
        page.close()
