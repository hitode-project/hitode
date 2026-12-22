"""Exercise the dev CLI without a device, compiler, game or shared session."""
import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import dev
from debug import development as sessions
from debug import interval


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
