"""Worktree-local development sessions. Only the selected broker or development APK is addressed."""
from __future__ import annotations

import argparse
from collections import deque
from contextlib import contextmanager
import hashlib
import json
import math
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import time
import uuid

import env
from . import hitode_control as control
from . import hitode_debug as debug
from . import interval
from . import webview

STATE = env.ROOT / 'target/dev'
RUNS = env.ROOT / 'target/investigations/dev'
WINDOW = STATE / 'screen-runner'
APP = 'org.hitode.launcher.dev'
screen_runner = env.module(env.ROOT / 'tools/android/screen-runner/build.py')


class Failure(RuntimeError):
    def __init__(self, code, message, **details):
        super().__init__(message)
        self.details = dict(code=code, message=message, **details)


def positive(value):
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise argparse.ArgumentTypeError('expected a positive finite number')
    return number


def count(value):
    n = int(value)
    if n <= 0:
        raise argparse.ArgumentTypeError('expected a positive integer')
    return n


def unique(parent, name, suffix=''):
    parent.mkdir(parents=True, exist_ok=True)
    return parent / f"{time.strftime('%Y%m%d-%H%M%S')}-{name}-{uuid.uuid4().hex[:8]}{suffix}"


def read(path):
    return json.loads(path.read_text(encoding='utf-8')) if path.exists() else {}


def save(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(f'.{os.getpid()}.tmp')
    tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding='utf-8')
    tmp.replace(path)


@contextmanager
def session_lock():
    """Keep the active check, build and registration together. Close releases the OS lock."""
    STATE.mkdir(parents=True, exist_ok=True)
    with (STATE / 'session.lock').open('a+b') as lock:
        try:
            if os.name == 'nt':
                import msvcrt
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except (BlockingIOError, PermissionError) as error:
            raise Failure('session_busy', 'Another command is starting or changing this session',
                          action='Wait for it to finish, then check status') from error
        yield


def context():
    return read(STATE / 'context.json') or {'target': 'mac' if env.apple() else 'android'}


def select(args):
    settings = context()
    target = getattr(args, 'target', None)
    if target and target != settings['target']:
        settings = {'target': target}
    if args.serial:
        settings['serial'] = args.serial
    if args.app or args.game or args.exe:
        for k in ('game', 'exe'):
            settings.pop(k, None)
        if args.game:
            settings['game'] = args.game
        if args.exe:
            settings['exe'] = args.exe
    if args.wine:
        settings['wine'] = args.wine
    if settings['target'] == 'mac':
        for key in ('exe', 'wine'):
            if key in settings:
                settings[key] = str(Path(settings[key]).expanduser().resolve())
        if args.app or args.serial:
            raise Failure('usage', '--app and --serial require the android target')
    elif 'game' in settings:
        raise Failure('usage', 'Use --exe with a path on the phone, or --app for its library')
    elif not all(settings.get(key, '/').startswith('/') for key in ('exe', 'wine')):
        raise Failure('usage', 'Android needs absolute device paths for --exe and --wine',
                      action='In Git Bash set MSYS_NO_PATHCONV=1, which stops it from rewriting them')
    if args.command == 'use':
        save(STATE / 'context.json', settings)
    return settings


def adb(serial, *args, timeout=15, check=True, binary=False):
    cmd = ['adb', *(['-s', serial] if serial else []), *args]
    result = subprocess.run(cmd, capture_output=True, timeout=timeout)
    if check and result.returncode:
        raise Failure('adb_failed', (result.stderr or result.stdout).decode(errors='replace').strip(),
                      action='Check devices and USB authorization')
    return result.stdout if binary else result.stdout.decode(errors='replace').strip()


def devices():
    present = bool(shutil.which('adb'))
    rows = []
    if present:
        for line in adb(None, 'devices', '-l').splitlines()[1:]:
            if line.strip():
                serial, state, *attrs = line.split()
                rows.append(dict(serial=serial, state=state, **dict(
                    word.split(':', 1) for word in attrs if word.startswith(('model:', 'product:')))))
    return {'mac': env.apple(), 'adb': present, 'android': rows, 'selected': context()}


def select_device(serial, *, single=False):
    serial = serial or os.environ.get('ANDROID_SERIAL')
    rows = devices()['android']
    connected = [r['serial'] for r in rows if r['state'] == 'device']
    if single and len(connected) > 1:
        raise Failure('device_selection', 'Tauri Android development needs one connected device',
                      action='Disconnect other Android devices and emulators, then retry ui android', devices=rows)
    matches = [device for device in connected if not serial or device == serial]
    if len(matches) != 1:
        raise Failure('device_selection', 'Select one authorized Android device',
                      action='Run devices, then use android --serial SERIAL', devices=rows)
    return matches[0]


def remaining(deadline, limit=None):
    if deadline is None:
        return limit
    left = deadline - time.monotonic()
    if left <= 0:
        raise Failure('timeout', 'Wait deadline exceeded', action='Check status and logs')
    return min(left, limit) if limit is not None else left


def package(session):
    return session.get('package', APP)


def app_pid(serial, deadline=None, name=APP):
    return adb(serial, 'shell', f'pidof {name} || true', timeout=remaining(deadline, 15))


def running(session, deadline=None):
    if not session:
        return False
    if session['kind'] == 'app':
        ended = Path(session['run']) / 'exited'
        if ended.exists():
            return False
        try:
            pid = app_pid(session['serial'], deadline, package(session))
        except Failure as error:
            if error.details['code'] == 'adb_failed':
                error.details['action'] = 'Reconnect the device or run down --forget to detach without stopping the app'
            raise
        if pid == session['pid']:
            return True
        if package(session) == screen_runner.PACKAGE:
            result = adb(session['serial'], 'shell', 'run-as', screen_runner.PACKAGE, 'cat', 'files/runner-exit',
                         check=False, timeout=remaining(deadline, 15)).split()
            if len(result) == 2 and result[0] == session['pid'] and result[1].isdigit():
                save(ended.parent / 'session.json', {'exit_code': int(result[1])})
        ended.touch()
        return False
    entry = control.read_entry(control.registry_dir() / f"{session['pid']}.json")
    return entry.get('run') == session['run'] and control.alive(session)


def active(deadline=None):
    session = read(STATE / 'session.json')
    return session if running(session, deadline) else None


def current(deadline=None):
    session = active(deadline)
    if not session:
        raise Failure('no_session', 'No active session in this worktree', action='Run use, then up')
    return session


def mac_inputs(config):
    import smoke
    codepage = 'auto'
    if 'game' in config:
        game = next((game for game in smoke.load(os.environ) if game.name == config['game']), None)
        if not game:
            raise Failure('unknown_game', f"Unknown sample {config['game']}", action='Run python tools/smoke.py --list')
        exe, codepage = game.exe, game.codepage
    else:
        exe = Path(config['exe']).expanduser()
    if not exe.is_file():
        raise Failure('missing_exe', f'No executable at {exe}')
    inputs = dict(os.environ)
    if 'wine' in config:
        inputs['ADV_WINE_DIST'] = config['wine']
    return exe.resolve(), codepage, env.wine_dist(inputs)


def start_mac(args, inputs, binary, run):
    exe, codepage, wine = inputs
    parser = argparse.ArgumentParser()
    control.play_session.add_launch_arguments(parser)
    options = parser.parse_args(['--exe', str(exe), '--wine', str(wine), '--output', str(run),
                                 '--binary', str(binary), '--pin-runner', '--audio',
                                 '--mode', 'headless' if args.headless else 'window'])
    options.headless_gpu = args.headless
    options.codepage, options.seed_data = codepage, args.seed_data
    options.debug, options.seconds = True, args.seconds
    return control.launch(options)


def require_unlocked(serial):
    """A game has no surface behind the lock screen."""
    adb(serial, 'shell', 'input', 'keyevent', 'KEYCODE_WAKEUP')
    windows = adb(serial, 'shell', 'dumpsys', 'window')
    if any(flag in windows for flag in ('isKeyguardShowing=true', 'mDreamingLockscreen=true')):
        raise Failure('device_locked', 'The Android screen is locked', action='Unlock the device, or use up --headless')


def install(serial, apk, name=APP):
    try:
        adb(serial, 'install', '-r', str(apk), timeout=180)
    except Failure as error:
        if 'INSTALL_FAILED_UPDATE_INCOMPATIBLE' in str(error):
            error.details['action'] = (f'The installed {name} has another signing key. '
                                       f'Uninstalling it with adb uninstall {name} deletes its library and saves')
        raise


def open_game(session, deadline):
    """Start the selected executable in the launcher, as its library would."""
    serial = session['serial']
    name = f"localabstract:webview_devtools_remote_{session['pid']}"
    port = adb(serial, 'forward', 'tcp:0', name, timeout=remaining(deadline, 15))
    try:
        while True:
            try:
                if webview.open_game(int(port), session['exe'], remaining(deadline, 8)):
                    return
            except OSError:
                if not running(session, deadline):
                    raise Failure('launch_failed', 'The development APK exited', action='Check logs') from None
            except ValueError as error:
                raise Failure('launch_failed', str(error), action='Check that the app can read the --exe path') from error
            time.sleep(min(.25, remaining(deadline)))
    finally:
        adb(serial, 'forward', '--remove', f'tcp:{port}', check=False)


def start_screen_runner(config, library, run):
    """Run adv-run as a library inside the small app that gives it a window."""
    serial, name = config['serial'], screen_runner.PACKAGE
    paths = env.screen_tools()
    installed = adb(serial, 'shell', f'dumpsys package {name} | grep versionName= || true')
    if f'versionName={screen_runner.version()}' not in installed.split():
        install(serial, screen_runner.build(paths['ANDROID_HOME'], paths['JAVA_HOME'], WINDOW), name)
    # Symbols stay in the build output; the device needs only the code.
    stripped = run / 'libadv_run_screen.so'
    strip = env.ndk_toolchain(Path(paths['NDK_HOME'])) / 'bin/llvm-strip'
    subprocess.run([shutil.which(str(strip)) or str(strip), '-o', str(stripped), str(library)], check=True)
    remote = '/data/local/tmp/hitode-' + uuid.uuid4().hex + '.so'
    try:
        adb(serial, 'push', str(stripped), remote, timeout=180)
        adb(serial, 'shell', 'chmod', '644', remote)
        adb(serial, 'shell', shlex.join(['run-as', name, 'mkdir', '-p', 'files']))
        adb(serial, 'shell', 'run-as', name, 'rm', '-f', 'files/runner-exit')
        adb(serial, 'shell', shlex.join(['run-as', name, 'cp', remote, 'files/' + stripped.name]), timeout=60)
    finally:
        adb(serial, 'shell', 'rm', '-f', remote, check=False)
    words = [config['exe'], '--wine', config['wine'], '--audio', '--debug']
    adb(serial, 'shell', shlex.join(['am', 'start', '-W', '-n', f'{name}/.RunnerActivity', '--esa', 'arguments',
                                     ','.join(word.replace(',', '\\,') for word in words)]), timeout=60)
    pid = app_pid(serial, name=name)
    if not pid:
        raise Failure('launch_failed', 'Android did not start the runner', action='Check logcat -s adv-run')
    return dict(kind='app', package=name, pid=pid, run=str(run))


def start_android(args, config, binary, run):
    serial = config['serial']
    if args.runner:
        run.mkdir()
        return start_screen_runner(config, binary, run)
    if on_screen(args, config):
        run.mkdir()
        install(serial, binary)
        adb(serial, 'shell', 'am', 'start', '-W', '-n', f'{APP}/org.hitode.launcher.MainActivity', timeout=60)
        pid = app_pid(serial)
        if not pid:
            raise Failure('launch_failed', 'Android did not start the development APK')
        adb(serial, 'shell', shlex.join(['run-as', APP, 'sh', '-c', f'echo {int(pid)} > cache/hitode-debug']))
        return dict(kind='app', pid=pid, run=str(run))
    remote = '/data/local/tmp/hitode-' + uuid.uuid4().hex
    run.mkdir()
    (run / 'bin').mkdir()
    pinned = Path(shutil.copy2(binary, run / 'bin' / 'adv-run'))
    guest_hash = adb(serial, 'shell', shlex.join(['sha256sum', config['exe']])).split()[0]
    command = ['./adv-run', config['exe'], '--wine', config['wine'], '--data-dir', remote + '/overlay',
               '--wine-prefix', remote + '/prefix', '--headless', '--headless-gpu', '--audio', '--debug',
               '--control-stdin', '--report', 'final.json', '--screenshot', 'final.png']
    if args.seconds:
        command.extend(['--seconds', str(args.seconds)])
    shell = f'cd {remote} && TMPDIR={remote} exec {shlex.join(command)}'
    metadata = dict(command=['adb', '-s', serial, 'shell', '-T', shell], serial=serial, device_dir=remote,
                    guest_exe_sha256=guest_hash, binary_sha256=hashlib.sha256(pinned.read_bytes()).hexdigest())
    adb(serial, 'shell', 'mkdir', remote)
    try:
        adb(serial, 'push', str(pinned), remote + '/adv-run', timeout=180)
        adb(serial, 'shell', 'chmod', '700', remote + '/adv-run')
        broker = control.start_broker(run, dict(os.environ), metadata)
    except BaseException:
        adb(serial, 'shell', 'rm', '-rf', remote, check=False)
        raise
    return dict(broker, device_dir=remote)


def on_screen(args, config):
    """Android runs in an app unless --headless asks for the bare runner."""
    return config['target'] == 'android' and not args.headless


def up(args, build_runner, build_apk):
    with session_lock():
        session = launch(args, build_runner, build_apk)
        deadline = time.monotonic() + args.timeout
        if session['kind'] == 'app':
            if 'exe' not in session:
                return status(session)
            if package(session) == APP:
                open_game(session, deadline)
    return wait_ready(session, deadline)


def launch(args, build_runner, build_apk):
    config = select(args)
    target = config['target']
    app = on_screen(args, config)
    if active():
        raise Failure('already_running', 'This worktree has a session', action='Check status, then down before up')
    if args.runner and target != 'android':
        raise Failure('usage', '--runner requires the android target')
    if target == 'mac' and not ('game' in config or 'exe' in config):
        raise Failure('missing_game', 'Select a game first', action='use mac --game NAME or use mac --exe PATH')
    if target == 'android':
        if args.seed_data or (app and args.seconds):
            raise Failure('usage', 'Use --seed-data on Mac. --seconds requires --headless.')
        if args.runner and (args.app or not all(k in config for k in ('exe', 'wine'))):
            raise Failure('usage', 'up --runner needs --exe and --wine')
        if not app and not all(k in config for k in ('exe', 'wine')):
            raise Failure('usage', 'up --headless needs --exe and --wine')
        config['serial'] = select_device(config.get('serial'))
        if app:
            # The debugger has one device-wide socket, so either app blocks the other.
            for name in (APP, screen_runner.PACKAGE):
                if app_pid(config['serial'], name=name):
                    raise Failure('app_running', f'{name} is already running. Close it before deploying a new build.')
            require_unlocked(config['serial'])
    inputs = mac_inputs(config) if target == 'mac' else config
    built = {}
    if args.binary:
        binary = args.binary.resolve(strict=True)
    else:
        if app and not args.runner:
            built = build_apk()
        else:
            built = build_runner(target, screen=app)
        binary = Path(built.get('apk') or built['binary'])
    run = unique(RUNS, target)
    start = start_mac if target == 'mac' else start_android
    session = {'kind': 'runner', **config, **start(args, inputs, binary, run), 'build': built}
    save(STATE / 'session.json', session)
    return session


def send(session, line, timeout=30):
    if not line.strip() or '\n' in line or '\r' in line:
        raise Failure('usage', 'Provide one nonempty control command')
    with control.connect_session(session, timeout) as (write, read_reply):
        write(line)
        reply = read_reply()
    if not reply:
        raise Failure('session_ended', 'Control connection closed', run=session['run'])
    data = json.loads(reply)
    if not data['ok']:
        message = data['text']
        raise Failure('timeout' if 'timed out' in message else 'control_failed', message, run=session['run'])
    return data['text']


@contextmanager
def debugger(session, deadline=None):
    port = client = None
    try:
        if session['target'] == 'mac':
            sockets = list(debug.socket_dir().glob(f"{session['runner_pid']}-*.sock"))
            if not sockets:
                raise ConnectionError('Waiting for the runner debugger')
            client = debug.Session(path=sockets[0], timeout=remaining(deadline, 8))
            client.info = client.read_info()
        else:
            port = adb(session['serial'], 'forward', 'tcp:0', 'localabstract:hitode-debug',
                       timeout=remaining(deadline, 15))
            client = debug.Session(port=int(port), timeout=remaining(deadline, 8))
        fields = client.info
        if session['kind'] == 'app':
            matches = fields['pid'] == session['pid']
        elif 'device_dir' in session:
            matches = fields['data_dir'] == session['device_dir'] + '/overlay'
        else:
            matches = fields['data_dir'] == str(Path(session['run']) / 'overlay')
        if not matches:
            raise Failure('wrong_session', 'The debugger belongs to a different session')
        if 'last_step_us' not in fields:
            raise Failure('old_debugger', 'This build lacks live counters', action='Run down, then up without --binary')
        yield client
    finally:
        if client:
            client.reader.close()
            client.sock.close()
        if port:
            # Always release an acquired forward, even if the wait just expired.
            timeout = 15 if deadline is None else max(.1, min(15, deadline - time.monotonic()))
            adb(session['serial'], 'forward', '--remove', f'tcp:{port}', check=False, timeout=timeout)


def state(session, info):
    now = int(info['unix_us'])
    last = int(info['last_frame_us'])
    step = int(info['last_step_us'])
    reasons = [k for k in ('paused', 'sleeping', 'frozen') if info[k] == 'true']
    return dict(target=session['target'], serial=session.get('serial'), run=session['run'],
                pid=int(info['pid']), build=info['build'], game=info['exe'],
                state='paused' if 'paused' in reasons or 'frozen' in reasons else 'running',
                flags=reasons, frames=int(info['frames']), last_frame_ms=(now-last)//1000 if last else None,
                last_step_ms=(now-step)//1000 if step else None,
                elapsed_s=round((now-int(info['started_unix_us']))/1e6, 2),
                sampler_hz=int(info['sampler_hz']), recording=(Path(session['run']) / 'recording.json').exists())


def exited(session):
    metadata = read(Path(session['run']) / 'session.json')
    return dict(state='exited', run=session['run'], exit_code=metadata.get('exit_code'))


def waiting(session, error):
    return dict(state='waiting', target=session['target'], run=session['run'], reason=str(error),
                action='Start a game in the launcher, or check shot' if session['kind'] == 'app' and package(session) == APP
                else 'Check logs if the debugger does not appear')


def status(session=None, deadline=None):
    session = session or read(STATE / 'session.json')
    if not session:
        return dict(state='idle', selected=context(), action='Run use, then up')
    if not running(session, deadline):
        return exited(session)
    try:
        with debugger(session, deadline) as client:
            return state(session, client.info)
    except (ConnectionError, FileNotFoundError) as error:
        return waiting(session, error)


def live(args):
    session = read(STATE / 'session.json')
    if not session:
        yield status()
        return
    n = 0
    while running(session):
        try:
            with debugger(session) as client:
                info = client.info
                previous = None
                while True:
                    result = state(session, info)
                    if previous:
                        elapsed = int(info['unix_us']) - int(previous['unix_us'])
                        if elapsed > 0:
                            frames = result['frames'] - int(previous['frames'])
                            result['fps'] = round(frames * 1e6 / elapsed, 1)
                    yield result
                    n += 1
                    if n == args.count:
                        return
                    time.sleep(args.interval)
                    previous, info = info, client.read_info()
        except (ConnectionError, FileNotFoundError) as error:
            if not running(session):
                break
            yield waiting(session, error)
            n += 1
            if n == args.count:
                return
            time.sleep(args.interval)
    yield exited(session)


def summary(result):
    if 'frames' not in result:
        return result['state'] + '  ' + result.get('action', result.get('run', ''))
    flags = ','.join(result['flags']) or result['state']
    def age(key):
        return f"{result[key]}ms" if result[key] is not None else '-'
    return (f"{result['target']} {flags}  {result['elapsed_s']:.1f}s  frames {result['frames']}  "
            f"{result.get('fps', '-')} fps  last {age('last_frame_ms')}  step {age('last_step_ms')}"
            + ('  REC' if result['recording'] else ''))


def wait_exit(session, deadline):
    while running(session, deadline):
        time.sleep(min(.1, remaining(deadline)))
    remaining(deadline)
    return exited(session)


def wait_ready(session, deadline):
    while True:
        result = status(session, deadline)
        remaining(deadline)
        if result['state'] in ('running', 'paused'):
            return result
        if result['state'] != 'waiting':
            raise Failure('launch_failed', 'Runner exited before debugger startup', run=session['run'],
                          log=str(Path(session['run']) / 'stderr.log'))
        time.sleep(min(.1, remaining(deadline)))


def wait(args):
    deadline = time.monotonic() + args.timeout
    condition = args.condition
    if condition in ('ready', 'exit') and args.values:
        raise Failure('usage', f'wait {condition} takes no additional arguments')
    if condition == 'exit':
        previous = read(STATE / 'session.json')
        if not previous:
            raise Failure('no_session', 'No run to wait for')
        return wait_exit(previous, deadline)
    session = current(deadline)
    if condition == 'ready':
        return wait_ready(session, deadline)
    words = ['--timeout', str(args.timeout), condition, *args.values]
    try:
        expected = control.parse_wait(words)
    except ValueError as error:
        raise Failure('usage', str(error)) from error
    if session['kind'] == 'app':
        if condition != 'frames':
            raise Failure('unsupported', 'Window and hit tests require adv-run')
        with debugger(session, deadline) as client:
            first = int(client.info['frames'])
            while True:
                client.sock.settimeout(remaining(deadline, 8))
                info = client.read_info()
                if int(info['frames']) - first >= expected['frames']:
                    break
                time.sleep(min(.1, remaining(deadline)))
        remaining(deadline)
        return state(session, info)
    words[1] = str(remaining(deadline))
    result = send(session, 'wait ' + ' '.join(words), remaining(deadline))
    remaining(deadline)
    return {'condition': expected, 'result': result}


def logs(args):
    last = read(STATE / 'session.json')
    if args.source == 'build':
        path = max((STATE / 'logs').glob('*-build-*.log'), key=lambda p: p.stat().st_mtime_ns, default=None)
    elif last.get('kind') == 'app':
        lines = adb(last['serial'], 'logcat', '-d', '--pid', last['pid'], '-t', str(args.lines))
        return {'path': 'logcat', 'lines': lines.splitlines()}
    else:
        path = Path(last['run']) / (args.source + '.log') if last else None
    if not path or not path.is_file():
        raise Failure('no_log', f'No {args.source} log yet')
    with path.open(encoding='utf-8', errors='replace') as stream:
        return {'path': str(path), 'lines': [line.rstrip() for line in deque(stream, args.lines)]}


def shot(session):
    if session['target'] == 'mac':
        return send(session, 'shot')
    path = unique(Path(session['run']) / 'shots', 'frame', '.png')
    if session['kind'] == 'app':
        ensure_foreground(session)
        path.write_bytes(adb(session['serial'], 'exec-out', 'screencap', '-p', binary=True))
    else:
        remote = session['device_dir'] + '/' + path.name
        send(session, 'capture ' + remote)
        adb(session['serial'], 'pull', remote, str(path))
    return str(path)


def ensure_foreground(session):
    windows = adb(session['serial'], 'shell', 'dumpsys', 'window')
    if not any('mCurrentFocus=' in line and package(session) + '/' in line for line in windows.splitlines()):
        raise Failure('not_foreground', 'Bring the app to the foreground first')


def ctl(session, words):
    if not words:
        raise Failure('usage', 'ctl needs a command, e.g. ctl key enter')
    if session['kind'] == 'app':
        if words[0] not in ('tap', 'swipe', 'keyevent', 'text'):
            raise Failure('unsupported', 'Use tap, swipe, keyevent or text for launcher input')
        ensure_foreground(session)
        adb(session['serial'], 'shell', shlex.join(['input', *words]))
        return {'sent': words}
    if words == ['windows']:
        return json.loads(send(session, 'windows-json'))
    if words[0] in ('shot', 'capture', 'report', 'checkpoint', 'close', 'wait', 'status'):
        raise Failure('usage', 'Use shot, triage, down, wait or status as a top-level command')
    reply = send(session, ' '.join(words))
    if words[0] == 'hit':
        return {'hit': json.loads(reply.removeprefix('hit '))}
    return {'ack': reply}


def execute(args):
    if args.command == 'down' and args.forget:
        with session_lock():
            path = STATE / 'session.json'
            session = read(path)
            if session.get('kind') != 'app':
                raise Failure('no_app', 'Only an Android app session can be detached')
            path.unlink()
            return dict(state='detached', run=session['run'], action='The app may still be running on the device')
    session = current()
    run = Path(session['run'])
    if args.command == 'down':
        if session['kind'] == 'app':
            if package(session) == APP:
                adb(session['serial'], 'shell', 'run-as', APP, 'rm', '-f', 'cache/hitode-debug')
            adb(session['serial'], 'shell', 'am', 'force-stop', package(session))
        else:
            send(session, 'close', timeout=62)
        return wait_exit(session, time.monotonic() + 50)
    if args.command == 'shot':
        return {'path': shot(session)}
    if args.command == 'ctl':
        return ctl(session, args.words)
    with debugger(session) as client:
        if args.command == 'rec':
            return interval.begin(run, client)
        if args.command == 'stop':
            return interval.stop(run, client)
        return interval.triage(unique(run, args.symptom), client, args.symptom, args.seconds,
                               lambda: shot(session))
