"""Exercise the dev CLI without a device, compiler, game or shared session."""
import contextlib
import io
import json
import os
from pathlib import Path
import socket
import struct
import sys
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import dev
from debug import development as sessions
from debug import interval
from debug import webview


def info(now, frames):
    return dict.fromkeys(interval.COUNTERS, '0') | dict(
        started_unix_us='1', unix_us=str(now), pid='42', frames=str(frames), build='test',
        exe='probe.exe', paused='false', sleeping='false', frozen='false', sampler_hz='500',
        last_step_us=str(now), last_frame_us='0')


class Development(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.run_dir = Path(folder.name)
        state = patch.object(sessions, 'STATE', self.run_dir)
        state.start()
        self.addCleanup(state.stop)
        self.session = dict(run=folder.name, kind='app', target='android', serial='test', pid='42')

    def cli(self, *args, code=0):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(dev.main([*args, '--json']), code)
        return json.loads(out.getvalue())

    def test_cli_context_and_errors(self):
        self.assertEqual(self.cli('status')['state'], 'idle')
        self.assertEqual(self.cli('shot', code=1)['error']['code'], 'no_session')
        self.assertEqual(self.cli('live', '--interval', 'nan', code=2)['error']['code'], 'usage')
        self.cli('use', 'android', '--app', '--serial', 'test')
        self.assertEqual(self.cli('use')['serial'], 'test')
        self.assertNotIn('serial', self.cli('use', 'mac', '--exe', 'probe.exe'))
        self.assertIn('--timeout', self.cli('wait', '--help')['help'])
        rewritten = self.cli('use', 'android', '--exe', 'Git/games/Game.exe', code=2)
        self.assertIn('MSYS_NO_PATHCONV', rewritten['error']['action'])

    def test_gate_reports_skipped_frontend(self):
        log = self.run_dir / 'check.log'
        log.write_text('skip  launcher: unchanged on this branch and not installed here\n')
        with patch.object(dev, 'run', return_value=str(log)), patch.object(sys, 'platform', 'darwin'):
            gate = self.cli('gate')
        self.assertNotIn('frontend', gate['passed'])
        self.assertEqual(gate['skipped'], ['frontend'])

    def test_up_is_exclusive(self):
        with sessions.session_lock():
            self.assertEqual(self.cli('up', code=1)['error']['code'], 'session_busy')
        self.assertEqual(self.cli('use', 'mac')['target'], 'mac')
        self.assertEqual(self.cli('up', code=1)['error']['code'], 'missing_game')

    def test_down_releases_device(self):
        sessions.save(self.run_dir / 'session.json', self.session)
        with patch.object(sessions, 'adb', side_effect=['42', '', '', '']):
            self.assertEqual(self.cli('down')['state'], 'exited')
            self.cli('use', 'mac')
            self.assertEqual(self.cli('status')['state'], 'exited')
            self.assertEqual(self.cli('wait', 'exit')['state'], 'exited')
            self.assertEqual(self.cli('up', code=1)['error']['code'], 'missing_game')

    def test_detach_disconnected_app(self):
        sessions.save(self.run_dir / 'session.json', self.session)
        with patch.object(sessions, 'adb', side_effect=sessions.Failure('adb_failed', 'offline')):
            self.assertIn('down --forget', self.cli('status', code=1)['error']['action'])
            self.assertEqual(self.cli('down', '--forget')['state'], 'detached')
            self.assertEqual(self.cli('status')['state'], 'idle')

    def android_up(self, *args, code=0, window='', page=None):
        """`up --binary` with a device that answers; returns the reply, adb calls and pages opened."""
        binary = self.run_dir / 'binary'
        binary.touch()
        calls = []

        def adb(serial, *words, **_):
            calls.append(words)
            if words[:3] == ('shell', 'dumpsys', 'window'):
                return window
            if words[0] == 'forward':
                return '1234'
            if words[0] == 'shell' and words[1].startswith('pidof'):
                return '42' if any(call[0] == 'install' for call in calls) else ''
            return 'hash  file'
        with patch.object(sessions, 'adb', side_effect=adb), patch.object(sessions, 'RUNS', self.run_dir / 'runs'), \
                patch.object(sessions, 'select_device', return_value='test'), \
                patch.object(sessions, 'wait_ready', return_value={'state': 'running'}), \
                patch.object(sessions.control, 'start_broker', return_value={'pid': 7, 'run': 'r'}) as broker, \
                patch.object(sessions.webview, 'open_game', side_effect=page or [True]) as opened:
            reply = self.cli('up', '--binary', str(binary), *args, code=code)
        return reply, calls, opened, broker

    def test_android_games_open_on_screen_by_default(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe')
        reply, calls, opened, broker = self.android_up(page=[ConnectionRefusedError(), False, True])
        self.assertEqual(reply['state'], 'running')
        self.assertEqual(opened.call_count, 3)
        self.assertEqual(opened.call_args.args[:2], (1234, '/games/a/Game.exe'))
        self.assertIn(('forward', 'tcp:0', 'localabstract:webview_devtools_remote_42'), calls)
        self.assertEqual(calls[-1], ('forward', '--remove', 'tcp:1234'))
        broker.assert_not_called()

    def test_android_headless_is_explicit(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe')
        self.assertEqual(self.android_up('--headless', code=2)[0]['error']['code'], 'usage')
        _, calls, opened, broker = self.android_up('--headless', '--wine', '/wine')
        broker.assert_called_once()
        opened.assert_not_called()
        self.assertNotIn('install', [call[0] for call in calls])

    def runner_up(self, *args, installed='', code=0):
        window = sessions.screen_runner
        started = []

        def adb(serial, *words, **_):
            calls.append(words)
            if words[0] == 'shell' and words[1].startswith('dumpsys package'):
                return installed
            if words[0] == 'shell' and words[1].startswith('am start'):
                started.append(words)
            if words[0] == 'shell' and words[1].startswith('pidof'):
                return '43' if started and window.PACKAGE in words[1] else ''
            return ''
        calls = []
        library = self.run_dir / 'library.so'
        library.touch()
        (self.run_dir / 'runs').mkdir(exist_ok=True)
        tools = {'ANDROID_HOME': 'sdk', 'JAVA_HOME': 'jdk', 'NDK_HOME': 'ndk'}
        with patch.object(sessions, 'adb', side_effect=adb), patch.object(sessions, 'RUNS', self.run_dir / 'runs'), \
                patch.object(sessions, 'select_device', return_value='test'), \
                patch.object(sessions, 'wait_ready', return_value={'state': 'running'}), \
                patch.object(sessions.env, 'screen_tools', return_value=tools), \
                patch.object(sessions.subprocess, 'run') as strip, \
                patch.object(window, 'build', return_value='window.apk'), \
                patch.object(sessions.webview, 'open_game') as opened:
            reply = self.cli('up', '--runner', '--binary', str(library), *args, code=code)
        opened.assert_not_called()
        return reply, calls, strip

    def test_runner_opens_in_its_own_window(self):
        self.cli('use', 'android', '--exe', '/games/a, b/Game.exe', '--wine', '/wine')
        name = sessions.screen_runner.PACKAGE
        reply, calls, strip = self.runner_up()
        self.assertEqual(reply['state'], 'running')
        self.assertIn(('install', '-r', 'window.apk'), calls)
        self.assertIn(str((self.run_dir / 'library.so').resolve()), strip.call_args.args[0])
        start = next(words[1] for words in calls if words[1].startswith('am start'))
        self.assertIn(f'{name}/.RunnerActivity', start)
        self.assertIn(r"'/games/a\, b/Game.exe,--wine,/wine,--audio,--debug'", start)
        pushed = next(words for words in calls if words[0] == 'push')[2]
        self.assertIn(('shell', 'rm', '-f', pushed), calls)
        session = sessions.read(sessions.STATE / 'session.json')
        self.assertEqual((session['kind'], session['package'], session['pid']), ('app', name, '43'))

        with patch.object(sessions, 'adb', side_effect=['43', '', '', '']) as adb:
            self.assertEqual(self.cli('down')['state'], 'exited')
        self.assertIn(('test', 'shell', 'am', 'force-stop', name), [call.args for call in adb.call_args_list])

    def test_runner_reports_exit_from_the_same_process(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe', '--wine', '/wine')
        self.runner_up()
        with patch.object(sessions, 'adb', side_effect=['', '43 17']):
            self.assertEqual(self.cli('wait', 'exit')['exit_code'], 17)

    def test_runner_window_is_installed_once(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe', '--wine', '/wine')
        _, calls, _ = self.runner_up(installed=f'    versionName={sessions.screen_runner.version()}')
        self.assertNotIn('install', [words[0] for words in calls])

    def test_changed_ffmpeg_is_linked_again(self):
        with tempfile.TemporaryDirectory() as folder, patch.object(dev, 'run') as run:
            root = Path(folder)
            prefix, output = root / 'ffmpeg', root / 'triple/debug/build/ffmpeg-sys-next/1/run/stdout'
            archive = prefix / 'lib/libavcodec.a'
            archive.parent.mkdir(parents=True)
            archive.touch()
            tools = {'FFMPEG_DIR': str(prefix), 'CARGO_TARGET_DIR': str(root)}
            dev.refresh_ffmpeg(tools, 'triple')
            run.assert_not_called()
            output.parent.mkdir(parents=True)
            # The compiler probe may print in the system's code page.
            output.write_bytes(b'\xa1\xa1\n' + f'cargo:rustc-link-search=native={archive.parent}\n'.encode())
            os.utime(archive, (1, 1))
            # Cleaning the development profile would leave this one stale.
            release = root / 'triple/release/build/ffmpeg-sys-next/1/run/stdout'
            release.parent.mkdir(parents=True)
            release.write_text('cargo:rustc-link-search=native=/other/lib\n', encoding='utf-8')
            dev.refresh_ffmpeg(tools, 'triple')
            run.assert_not_called()
            later = output.stat().st_mtime + 10
            os.utime(archive, (later, later))
            dev.refresh_ffmpeg(tools, 'triple')
            self.assertEqual(run.call_args.args[0],
                             ['cargo', 'clean', '-p', 'ffmpeg-sys-next', '--target', 'triple'])
            run.reset_mock()
            os.utime(archive, (1, 1))
            output.write_text('cargo:rustc-link-search=native=/other/lib\n', encoding='utf-8')
            dev.refresh_ffmpeg(tools, 'triple')
            run.assert_called_once()

    def test_runner_needs_a_game_and_wine(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe')
        reply, calls, _ = self.runner_up(code=2)
        self.assertEqual(reply['error']['code'], 'usage')
        self.assertEqual(calls, [])
        self.assertEqual(self.runner_up('--headless', code=2)[0]['error']['code'], 'usage')

    def test_locked_screen_stops_before_the_install(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe')
        reply, calls, _, _ = self.android_up(code=1, window='isKeyguardShowing=true')
        self.assertEqual(reply['error']['code'], 'device_locked')
        self.assertNotIn('install', [call[0] for call in calls])

    def test_launcher_refusal_is_reported(self):
        self.cli('use', 'android', '--exe', '/games/a/Game.exe')
        reply, calls, _, _ = self.android_up(code=1, page=ValueError('no such folder'))
        self.assertIn('no such folder', reply['error']['message'])
        self.assertEqual(calls[-1], ('forward', '--remove', 'tcp:1234'))

    def test_devtools_page_evaluates(self):
        server = socket.create_server(('127.0.0.1', 0))
        self.addCleanup(server.close)
        port = server.getsockname()[1]
        received = []

        def request(peer):
            head = b''
            while not head.endswith(b'\r\n\r\n'):
                head += peer.recv(1)
            return head

        def frame(opcode, data, final=True):
            size = bytes([len(data)]) if len(data) < 126 else b'\x7e' + struct.pack('>H', len(data))
            return bytes([final << 7 | opcode]) + size + data

        def serve():
            with server.accept()[0] as peer:
                request(peer)
                body = json.dumps([{'type': 'page', 'webSocketDebuggerUrl': 'ws://host/devtools/page/1'}]).encode()
                peer.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n' % len(body) + body)
            with server.accept()[0] as peer:
                received.append(request(peer))
                peer.sendall(b'HTTP/1.1 101 Switching Protocols\r\n\r\n')
                with peer.makefile('rb') as reader:
                    size = reader.read(2)[1] & 127
                    if size == 126:
                        size, = struct.unpack('>H', reader.read(2))
                    mask = reader.read(4)
                    received.append(json.loads(bytes(b ^ mask[i % 4] for i, b in enumerate(reader.read(size)))))
                    # An event, a ping and a reply in two fragments.
                    reply = json.dumps({'id': 1, 'result': {'result': {'value': 'x' * 200}}}).encode()
                    peer.sendall(frame(1, b'{"method": "event"}') + frame(9, b'') +
                                 frame(1, reply[:90], False) + frame(0, reply[90:]))
                    reader.read(6)
        thread = threading.Thread(target=serve)
        thread.start()
        page = webview.Page(port)
        try:
            self.assertEqual(page.evaluate('1 + 1'), 'x' * 200)
        finally:
            page.close()
            thread.join(8)
        self.assertTrue(received[0].startswith(b'GET /devtools/page/1 '))
        self.assertEqual(received[1]['params']['expression'], '1 + 1')

    def test_never_guess_between_devices(self):
        rows = 'List of devices attached\none device model:A\ntwo device\nthree unauthorized'
        with patch.object(sessions, 'adb', return_value=rows), patch('shutil.which', return_value='adb'), \
                patch.dict('os.environ', {'ANDROID_SERIAL': ''}):
            with self.assertRaises(sessions.Failure):
                sessions.select_device(None)
            self.assertEqual(sessions.select_device('two'), 'two')
            with self.assertRaisesRegex(sessions.Failure, 'one connected device'):
                sessions.select_device('two', single=True)
            with self.assertRaises(sessions.Failure):
                sessions.select_device('three')

    def test_wrong_debugger_releases_forward(self):
        with patch.object(sessions, 'adb', return_value='1234') as adb, \
                patch.object(sessions.debug, 'Session') as client:
            client.return_value.info = {'pid': '41'}
            with self.assertRaisesRegex(sessions.Failure, 'different session'):
                with sessions.debugger(self.session):
                    self.fail('wrong process')
            adb.assert_called_with('test', 'forward', '--remove', 'tcp:1234', check=False, timeout=15)

    def test_wait_rejects_late_device_reply(self):
        sessions.save(self.run_dir / 'session.json', self.session)
        with patch.object(sessions, 'adb', return_value='') as adb, \
                patch.object(sessions.time, 'monotonic', side_effect=[0, .01, .25]):
            result = self.cli('wait', 'exit', '--timeout', '.02', code=1)
        self.assertEqual(result['error']['code'], 'timeout')
        self.assertAlmostEqual(adb.call_args.kwargs['timeout'], .01)

    def test_live_json_lines(self):
        sessions.save(self.run_dir / 'session.json', self.session)
        out = io.StringIO()
        with patch.object(sessions, 'adb', return_value='42'), patch.object(sessions.debug, 'Session') as client, \
                contextlib.redirect_stdout(out):
            client.return_value.info = info(1_000_000, 7)
            client.return_value.read_info.return_value = info(1_500_000, 10) | {'paused': 'true'}
            self.assertEqual(dev.main(['--json', 'live', '--count', '2', '--interval', '.001']), 0)
        first, last = map(json.loads, out.getvalue().splitlines())
        self.assertEqual(first['state'], 'running')
        self.assertEqual(last['state'], 'paused')
        self.assertEqual(last['fps'], 6)

    def test_recording_slices_on_device_clock(self):
        client = Mock(info=info(100, 5))
        interval.begin(self.run_dir, client)
        with self.assertRaisesRegex(interval.RecordingError, 'already open'):
            interval.begin(self.run_dir, client)
        client.info = info(200, 8) | {'started_unix_us': '9'}
        with self.assertRaisesRegex(interval.RecordingError, 'changed'):
            interval.stop(self.run_dir, client)
        client.info = info(200, 8)
        client.text.side_effect = ['unix_us\tbusy_us\n150\t0\n',
                                   'unix_us\tkind\teip\tsymbol\n100\tIdle\t-\t-\n200\tGuest\tA\t-\n201\tIdle\t-\t-']
        result = interval.stop(self.run_dir, client)
        self.assertEqual(result['delta']['frames'], 3)
        self.assertEqual(result['sample_kinds'], {'Guest': 1})
        self.assertEqual(result['sample_coverage'], 'start_retained')
        self.assertTrue((Path(result['directory']) / 'summary.json').is_file())
        with self.assertRaisesRegex(interval.RecordingError, 'No recording'):
            interval.stop(self.run_dir, client)

    def test_stall_keeps_immediate_evidence(self):
        client = Mock(info=info(200, 8))
        client.text.side_effect = ['unix_us\tbusy_us', 'unix_us\tkind', RuntimeError('no guest boundary')]
        directory = self.run_dir / 'stall'
        result = interval.triage(directory, client, 'stall', 2, None)
        self.assertTrue(result['partial'])
        self.assertIn('threads', result['errors'])
        self.assertTrue((directory / 'timeline.tsv').exists())
