#!/usr/bin/env python3
"""Develop Hitode. Start with doctor, use a target, then up and status."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

import env
from debug import development as dev

JSON = False
ROOT = env.ROOT
LAUNCHER = ROOT / 'apps/adv-launcher'
APK = LAUNCHER / 'src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk'
# RustPlugin.kt passes the same directory.
ANDROID_ASSETS = LAUNCHER / 'src-tauri/gen/android/app/build/generated/rustAssets/debug'
PORTABLE = ['-p', 'adv-pe', '-p', 'adv-report', '-p', 'adv-codepage']


def doctor(target):
    """Inspect tools without starting adb, fetching assets or compiling."""
    programs = {name: shutil.which(name) for name in
                ('node', 'pnpm', 'cargo', 'rustup', 'cargo-ndk', 'adb', 'sccache')}
    missing = [f'Install {name} on PATH' for name in ('node', 'pnpm') if not programs[name]]
    if not (LAUNCHER / 'node_modules').is_dir():
        missing.append('pnpm --dir apps/adv-launcher install --frozen-lockfile')
    mobile = [f'Install {name} on PATH' for name in ('cargo', 'cargo-ndk', 'adb') if not programs[name]]
    targets = env.output('rustup', 'target', 'list', '--installed') or ''
    if 'aarch64-linux-android' not in targets.split():
        mobile.append('rustup target add aarch64-linux-android')
    paths, issues = env.android(os.environ)
    mobile.extend(issues)
    mac = []
    if not env.apple():
        mac.append('Mac sessions need an Apple silicon Mac')
    else:
        if not programs['cargo']:
            mac.append('Install cargo on PATH')
        try:
            env.cargo('mac')
        except env.Missing as error:
            mac.extend(error.problems)
    try:
        env.wine_dist(os.environ, download=False)
    except env.Missing as error:
        mobile.extend(error.problems)
        mac.extend(error.problems)
    desktop = missing + (mac if sys.platform != 'win32' else
                         ([] if programs['cargo'] else ['Install the Rust MSVC toolchain']))
    capabilities = {'browser': not missing, 'mac': not mac, 'desktop': not desktop,
                    'android': not missing and not mobile,
                    'runner': bool(programs['cargo-ndk'] and paths['ANDROID_NDK_HOME']
                                   and Path(paths['ANDROID_NDK_HOME']).is_dir()
                                   and 'aarch64-linux-android' in targets.split())}
    required = {'mac': mac, 'desktop': desktop, 'android': missing + mobile}.get(target, missing)
    return dict(ok=not required, host=sys.platform, tools=programs, capabilities=capabilities,
                missing=required, android_issues=mobile, mac_issues=mac)


def run(command, *, cwd=ROOT, tools=None, stage='build', interactive=False):
    """Keep subprocess chatter off the JSON stream. Save finite commands for inspection."""
    if interactive:
        subprocess.run(command, cwd=cwd, env=tools, stdout=sys.stderr, check=True)
        return
    log = dev.unique(dev.STATE / 'logs', stage, '.log')
    if not JSON:
        print(f'{stage}  {log}', file=sys.stderr, flush=True)
    with log.open('wb', buffering=0) as stream:
        with subprocess.Popen(command, cwd=cwd, env=tools, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT) as proc:
            for line in proc.stdout:
                stream.write(line)
                if not JSON:
                    sys.stderr.buffer.write(line)
            code = proc.wait()
    if code:
        raise dev.Failure(f'{stage}_failed', f'{stage} exited with code {code}', log=str(log))
    return str(log)


def gate(android):
    skipped = []
    logs = [run([sys.executable, '-m', 'unittest', 'discover', '-s', 'tools/debug'], stage='dev_tests')]
    if sys.platform == 'win32':
        scope = ['repository', 'frontend', 'adv-pe', 'adv-report', 'adv-codepage', 'adv-launcher']
        logs.append(run([sys.executable, 'tools/check.py', '--all'], stage='check',
                        tools=dict(os.environ, PYTHONUTF8='1')))
        logs.append(run(['cargo', 'clippy', '--locked', *PORTABLE, '--all-targets', '--', '-D', 'warnings'],
                        stage='clippy'))
        logs.append(run(['cargo', 'clippy', '--locked', '-p', 'adv-launcher', '--lib', '--', '-D', 'warnings'],
                        stage='desktop_clippy'))
        logs.append(run(['cargo', 'test', '--locked', *PORTABLE, '-p', 'adv-launcher'], stage='test'))
    else:
        scope = ['repository', 'frontend', 'workspace']
        logs.append(run([sys.executable, 'tools/check.py', '--ci'], stage='check'))
        if 'skip  launcher:' in Path(logs[-1]).read_text(encoding='utf-8', errors='replace'):
            scope.remove('frontend')
            skipped.append('frontend')
    if android:
        logs.append(run([sys.executable, 'tools/lint.py', 'android'], stage='android_clippy'))
        scope.append('android_clippy')
    return {'passed': ['dev_tests', *scope], 'skipped': skipped, 'logs': logs}


def refresh_ffmpeg(tools, triple=None):
    """Make Cargo link the FFmpeg of FFMPEG_DIR.

    ffmpeg-sys-next bundles the static libraries into its rlib, and its build
    script does not watch the prefix, so Cargo keeps an earlier FFmpeg.
    """
    libraries = Path(tools['FFMPEG_DIR']) / 'lib'
    root = ROOT / tools.get('CARGO_TARGET_DIR', 'target') / (triple or '')
    newest = max((path.stat().st_mtime for path in libraries.glob('*.a')), default=0)
    for output in root.glob('debug/build/ffmpeg-sys-next/*/run/stdout'):
        linked = [Path(line.split('native=', 1)[1]) for line in output.read_text(encoding='utf-8', errors='replace').splitlines()
                  if line.startswith('cargo:rustc-link-search=native=')]
        if libraries not in linked or output.stat().st_mtime < newest:
            command = ['cargo', 'clean', '-p', 'ffmpeg-sys-next']
            run(command + (['--target', triple] if triple else []), tools=tools, stage='clean_ffmpeg')
            return


def build_runner(target, screen=False):
    tools = dict(os.environ)
    command = ['cargo']
    # Homebrew's prefix for Mac builds has no build record.
    media = target == 'mac' or (Path(tools.get('FFMPEG_DIR', '')) / 'build.json').is_file()
    if target == 'android':
        if media:
            tools = env.cargo('android')
        paths, _ = env.android(tools)
        if not paths['ANDROID_NDK_HOME']:
            raise env.Missing(['set ANDROID_NDK_HOME to the Android NDK directory'])
        tools['ANDROID_NDK_HOME'] = paths['ANDROID_NDK_HOME']
        if not media:
            print('media  off: movies will not play; set FFMPEG_DIR to an Android FFmpeg prefix', file=sys.stderr)
        command += ['ndk', '-t', 'arm64-v8a', '--platform', env.android_api()]
    else:
        if not env.apple():
            raise env.Missing(['The mac runner needs an Apple silicon Mac'])
        tools = env.cargo('mac')
    tools.setdefault('CARGO_PROFILE_DEV_OPT_LEVEL', '2')
    command += ['build', '--locked', '-p', 'adv-run']
    if media:
        refresh_ffmpeg(tools, 'aarch64-linux-android' if target == 'android' else None)
        command += ['--features', 'adv-shell/media']
    if screen:
        command += ['--example', 'adv_run_screen']
    log = run(command, tools=tools)
    root = Path(tools.get('CARGO_TARGET_DIR', ROOT / 'target'))
    if target == 'android':
        root /= 'aarch64-linux-android'
    if screen:
        library = (ROOT / root / 'debug/examples/libadv_run_screen.so').resolve()
        return {'binary': str(library), **screen_window(), 'media': media, 'log': log}
    return {'binary': str((ROOT / root / 'debug/adv-run').resolve()), 'media': media, 'log': log}


def screen_window():
    """The APK that gives the runner library a window; built again only when its sources change."""
    tools = env.screen_tools()
    return {'window': str(dev.screen_runner.build(tools['ANDROID_HOME'], tools['JAVA_HOME'], dev.WINDOW))}


def launcher(command, target, serial=None):
    pnpm = shutil.which('pnpm')
    if not pnpm:
        raise env.Missing(['missing pnpm on PATH'])
    if target == 'browser':
        run([pnpm, 'dev'], cwd=LAUNCHER, interactive=True)
        return {}
    if target == 'desktop':
        if sys.platform == 'win32':
            run([pnpm, 'tauri', 'dev'], cwd=LAUNCHER, interactive=True)
            return {}
        target = 'mac'
    if target == 'mac' and not env.apple():
        raise env.Missing(['ui mac needs an Apple silicon Mac'])
    tools = env.cargo(target)
    refresh_ffmpeg(tools, 'aarch64-linux-android' if target == 'android' else None)
    tools['ADV_WINE_DIST'] = str(env.wine_dist(tools))
    if target == 'mac':
        run([pnpm, 'tauri', 'dev'], cwd=LAUNCHER, tools=tools, interactive=True)
        return {}
    tools.setdefault('CARGO_PROFILE_DEV_OPT_LEVEL', '2')
    if sys.platform == 'win32':
        # Kotlin's incremental caches fail when Cargo's registry, which holds the
        # plugin sources, and the checkout are on different drives.
        tools.setdefault('ORG_GRADLE_PROJECT_kotlin.incremental', 'false')
    if command == 'build':
        # Tauri compiles the launcher before Gradle does. With the directory
        # Gradle passes, Cargo finds the second compilation up to date.
        tools['HITODE_ANDROID_ASSET_DIR'] = str(ANDROID_ASSETS)
        log = run([pnpm, 'tauri', 'android', 'build', '--ci', '--apk', '--target', 'aarch64', '--debug'],
                  cwd=LAUNCHER, tools=tools)
        check = run([sys.executable, 'tools/android/check-apk.py', APK], stage='check_apk')
        return {'apk': str(APK), 'logs': [log, check]}
    # Tauri matches its positional argument against display names, not adb serials.
    tools['ANDROID_SERIAL'] = dev.select_device(serial, single=True)
    port = 'tcp:5173'
    mappings = subprocess.check_output(['adb', 'reverse', '--list'], env=tools, text=True)
    existing = any(line.split()[-2:] == [port, port] for line in mappings.splitlines())
    if not existing:
        subprocess.run(['adb', 'reverse', '--no-rebind', port, port], env=tools, check=True, stdout=sys.stderr)
    try:
        run([pnpm, 'tauri', 'android', 'dev', '--host', '127.0.0.1'],
            cwd=LAUNCHER, tools=tools, interactive=True)
    finally:
        if not existing:
            subprocess.run(['adb', 'reverse', '--remove', port], env=tools, stdout=sys.stderr)
    return {}


class Parser(argparse.ArgumentParser):
    def print_help(self, file=None):
        if JSON:
            emit(self.prog.split()[-1], {'help': self.format_help()})
        else:
            super().print_help(file)

    def error(self, message):
        raise dev.Failure('usage', message, action=f'{self.prog} --help')


def parser():
    cli = Parser(prog='python tools/dev.py', description=__doc__,
                 epilog='Example: use mac --game example, up --headless, wait frames 5, shot, down. '
                        'Add --json anywhere. Live output is JSON Lines.')
    cli.add_argument('--json', action='store_true', help='machine-readable results and errors on stdout')
    commands = cli.add_subparsers(dest='command', required=True)
    def add(name, help_text):
        return commands.add_parser(name, help=help_text, description=help_text)
    add('doctor', 'check browser, desktop, Mac runner or Android prerequisites').add_argument(
        'target', nargs='?', choices=['mac', 'desktop', 'android'])
    add('gate', 'run host checks, optionally Android Clippy').add_argument('target', nargs='?', choices=['android'])
    ui = add('ui', 'start Vite or a Tauri development session')
    ui.add_argument('target', nargs='?', default='browser', choices=['browser', 'desktop', 'mac', 'android'])
    ui.add_argument('--serial')
    add('build', 'build the APK (android), Android ELF (runner), Android runner with a window (screen) '
        'or macOS runner (mac)').add_argument('target', choices=['android', 'runner', 'screen', 'mac'])
    add('devices', 'list local and adb targets with authorization state')
    use = add('use', 'show or set this worktree’s target and game')
    use.add_argument('target', nargs='?', choices=['mac', 'android'])
    up = add('up', 'build and start the selected game, on screen unless --headless')
    for cmd in (use, up):
        cmd.add_argument('--serial', help='adb device serial')
        game = cmd.add_mutually_exclusive_group()
        game.add_argument('--game', help='name in smoke.json (Mac)')
        game.add_argument('--exe', help='executable path on the target; on Android it opens in the launcher')
        game.add_argument('--app', action='store_true', help='only open the Android launcher, to select a game on the phone')
        cmd.add_argument('--wine', help='Wine distribution path on the target (Mac, or Android with --headless or --runner)')
    up.add_argument('--binary', type=Path, help='use this local runner, runner library or APK instead of building')
    window = up.add_mutually_exclusive_group()
    window.add_argument('--headless', action='store_true', help='run without a window; on Android the adb runner instead of the launcher')
    window.add_argument('--runner', action='store_true', help='on Android, run adv-run on screen with a frame rate display instead of the launcher')
    up.add_argument('--seconds', type=dev.positive, help='limit runner lifetime (Mac, or Android with --headless)')
    up.add_argument('--seed-data', type=Path, help='copy a Mac data root into the isolated run')
    up.add_argument('--timeout', type=dev.positive, default=60, help='startup timeout in seconds')
    add('down', 'close the current session, keeping the run directory').add_argument(
        '--forget', action='store_true', help='detach a disconnected Android app without stopping it')
    add('status', 'show target, game, lifecycle, frame count and recording status')
    live = add('live', 'stream status until exit or Ctrl+C')
    live.add_argument('--interval', type=dev.positive, default=1)
    live.add_argument('--count', type=dev.count, help='stop after N updates')
    wait = add('wait', 'wait for readiness, exit, N additional frames, window TEXT or hit X Y [TEXT]')
    wait.add_argument('condition', choices=['ready', 'exit', 'frames', 'window', 'hit'])
    wait.add_argument('values', nargs='*')
    wait.add_argument('--timeout', type=dev.positive, default=30)
    add('ctl', 'runner: key enter, click X Y, hit X Y, windows, text TEXT. '
        'Android app: tap, swipe, keyevent or text').add_argument(
        'words', nargs=argparse.REMAINDER)
    add('shot', 'capture a PNG in the current run directory')
    logs = add('logs', 'show recent runner, broker or build output')
    logs.add_argument('source', nargs='?', default='stderr', choices=['stderr', 'stdout', 'broker', 'build'])
    logs.add_argument('--lines', type=dev.count, default=30)
    add('rec', 'begin an interval without resetting the guest counters')
    add('stop', 'end the recording and save interval counters and samples without closing the game')
    triage = add('triage', 'collect evidence for one symptom without restarting the game')
    triage.add_argument('symptom', choices=['stall', 'slow', 'graphics', 'audio'])
    triage.add_argument('--seconds', type=dev.count, default=10, help='recent history to inspect (default 10)')
    return cli


def dispatch(a):
    cmd = a.command
    if cmd == 'doctor':
        return doctor(a.target)
    if cmd == 'gate':
        return gate(a.target == 'android')
    if cmd == 'build' and a.target != 'android':
        return build_runner('mac' if a.target == 'mac' else 'android', screen=a.target == 'screen')
    if cmd in ('build', 'ui'):
        return launcher(cmd, a.target, getattr(a, 'serial', None) or dev.context().get('serial'))
    if cmd == 'devices':
        return dev.devices()
    if cmd == 'use':
        return dev.select(a)
    if cmd == 'up':
        return dev.up(a, build_runner, lambda: launcher('build', 'android'))
    if cmd == 'logs':
        return dev.logs(a)
    if cmd == 'live':
        try:
            for result in dev.live(a):
                emit(cmd, result)
        finally:
            if not JSON and sys.stdout.isatty():
                print()
        return None
    if cmd == 'status':
        return dev.status()
    if cmd == 'wait':
        return dev.wait(a)
    return dev.execute(a)


def emit(cmd, result):
    if JSON:
        print(json.dumps({'command': cmd, 'ok': True, **result}, ensure_ascii=False), flush=True)
        return
    if 'error' in result and 'capabilities' not in result:
        error = result['error']
        print(f"Error [{error['code']}] {error['message']}", file=sys.stderr)
        for key in ('action', 'log', 'run'):
            if key in error:
                print(f"  {key}  {error[key]}", file=sys.stderr)
    elif cmd == 'live':
        line = dev.summary(result)
        if sys.stdout.isatty():
            width = shutil.get_terminal_size().columns - 1
            print('\r' + line[:width].ljust(width), end='', flush=True)
        else:
            print(line, flush=True)
    elif cmd == 'doctor':
        print('Host  ' + result['host'])
        for key, available in result['capabilities'].items():
            print(f"  {'ok' if available else '--'}  {key}")
        for problem in dict.fromkeys(result['missing']):
            print(f'  - {problem}')
    elif cmd == 'devices':
        print('Mac         ' + ('available' if result['mac'] else 'unavailable'))
        if not result['android']:
            print('Android     ' + ('no devices' if result['adb'] else 'adb missing on PATH'))
        for device in result['android']:
            print(f"Android     {device['serial']}  {device['state']}  {device.get('model', '')}")
        print('Selected    ' + '  '.join(result['selected'].values()))
    elif cmd in ('up', 'status', 'wait') and 'frames' in result:
        print(dev.summary(result))
        print(result['game'])
        print(result['run'])
    elif cmd == 'wait' and 'result' in result:
        print(result['result'])
    elif cmd in ('stop', 'triage'):
        print(dev.interval.describe(result))
    elif cmd == 'ctl' and 'windows' in result:
        print(dev.control.window_summary(result))
    elif cmd == 'ctl' and 'hit' in result:
        window = result['hit']
        print(f"{window['hwnd']:#x} {window['class']} {window['text']}" if window else 'No window')
    elif cmd == 'logs':
        print(result['path'], *result['lines'], sep='\n')
    else:
        for key, value in result.items():
            if isinstance(value, (list, dict)):
                value = json.dumps(value, ensure_ascii=False, indent=2)
            if value is not None:
                print(f'{key:16} {value}')


def main(argv):
    global JSON
    end = argv.index('--') if '--' in argv else len(argv)
    JSON = '--json' in argv[:end]
    argv = [arg for arg in argv[:end] if arg != '--json'] + argv[end:]
    cmd = argv[0] if argv else None
    try:
        cli = parser()
        if not argv and not JSON:
            cli.print_help()
            return 0
        args = cli.parse_args(argv)
        result = dispatch(args)
        if result is not None:
            if not result.get('ok', True):
                result['error'] = dict(code='missing_tools', message='Missing development tools',
                                       action='\n'.join(result['missing']))
            emit(cmd, result)
            return 0 if result.get('ok', True) else 1
        return 0
    except SystemExit as failure:
        if failure.code == 0:
            return 0
        error = dev.Failure('operation_failed', str(failure))
    except dev.interval.RecordingError as failure:
        error = dev.Failure(failure.code, str(failure))
    except KeyboardInterrupt:
        if cmd == 'live':
            return 0
        error = dev.Failure('interrupted', 'Command interrupted')
    except dev.Failure as failure:
        error = failure
    except env.Missing as missing:
        error = dev.Failure('missing_tools', str(missing), action='Run doctor or doctor android')
    except subprocess.CalledProcessError as failure:
        error = dev.Failure('command_failed', str(failure))
    except (TimeoutError, subprocess.TimeoutExpired) as failure:
        error = dev.Failure('timeout', str(failure))
    except ConnectionError as failure:
        error = dev.Failure('disconnected', str(failure), action='Check status, then wait ready or inspect logs')
    except (OSError, ValueError, RuntimeError, KeyError) as failure:
        error = dev.Failure('operation_failed', str(failure))
    emit(cmd, {'ok': False, 'error': error.details})
    return 2 if error.details['code'] == 'usage' else 1


if __name__ == '__main__':
    if '--json' in sys.argv:
        sys.stdout.reconfigure(encoding='utf-8')
    sys.exit(main(sys.argv[1:]))
