#!/usr/bin/env python3
"""Build the APK that gives adv-run an Android window.

It holds no native code: tools/dev.py copies the runner library into the
installed app, so this changes only with the files beside this script.
"""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import zipfile

if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
import env

HERE = Path(__file__).resolve().parent
# The runner reads its General MIDI bank from the APK, as in the launcher.
BANK = HERE.parents[2] / 'vendor/fluidr3mono/FluidR3Mono_GM.sf3'
PACKAGE = 'org.hitode.runner'


def version():
    digest = hashlib.sha256()
    for name in ('AndroidManifest.xml', 'RunnerActivity.java', 'build.py'):
        digest.update((HERE / name).read_bytes().replace(b'\r\n', b'\n'))
    digest.update(BANK.read_bytes())
    return digest.hexdigest()[:16]


def build(sdk, java, output):
    """Build and sign the APK unless `output` holds this version already."""
    sdk = Path(sdk)
    tools = sdk / 'build-tools/36.0.0'
    platform = sdk / 'platforms/android-36/android.jar'
    signed = output / f'{version()}.apk'
    if signed.is_file():
        return signed
    shutil.rmtree(output, ignore_errors=True)
    (output / 'classes').mkdir(parents=True)
    java = Path(java) / 'bin'
    unsigned, aligned = output / 'unsigned.apk', output / 'aligned.apk'

    def jar(name, main, *args):
        # The SDK's own wrappers are shell scripts, or batch files on Windows.
        subprocess.run([java / 'java', '-cp', tools / 'lib' / name, main, *args], check=True)

    subprocess.run([java / 'javac', '-nowarn', '--release', '17',
                    '-classpath', platform, '-d', output / 'classes', HERE / 'RunnerActivity.java'], check=True)
    jar('d8.jar', 'com.android.tools.r8.D8', '--lib', platform, '--min-api', '29', '--output', output,
        *sorted((output / 'classes').rglob('*.class')))
    subprocess.run([tools / 'aapt2', 'link', '-I', platform, '--manifest', HERE / 'AndroidManifest.xml',
                    '--version-code', '1', '--version-name', version(), '-o', unsigned], check=True)
    with zipfile.ZipFile(unsigned, 'a', compression=zipfile.ZIP_DEFLATED) as apk:
        apk.write(output / 'classes.dex', 'classes.dex')
        apk.write(BANK, 'assets/' + BANK.name)
    subprocess.run([tools / 'zipalign', '-f', '4', unsigned, aligned], check=True)
    jar('apksigner.jar', 'com.android.apksigner.ApkSignerTool', 'sign', '--ks',
        env.debug_keystore(java.parent), '--ks-pass', 'pass:android', '--key-pass', 'pass:android',
        '--out', aligned.with_name('signed.apk'), aligned)
    aligned.with_name('signed.apk').replace(signed)
    return signed


if __name__ == '__main__':
    print(build(os.environ['ANDROID_HOME'], os.environ['JAVA_HOME'], Path(sys.argv[1])))
