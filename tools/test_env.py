"""Tests for tools/env.py."""
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import env  # noqa: E402


class EnvTests(unittest.TestCase):
    def test_unknown_platform_is_rejected(self):
        with self.assertRaises(ValueError):
            env.cargo('windows', {})

    def test_ios_needs_an_apple_silicon_mac(self):
        with mock.patch.object(env, 'apple', return_value=False):
            self.assertEqual(env.cargo('mac', {'A': '1'}), {'A': '1'})
            with self.assertRaisesRegex(env.Missing, 'ios builds on an Apple silicon Mac'):
                env.cargo('ios', {})

    def test_windows_android_uses_the_prebuilt_prefix_and_ndk_sysroot(self):
        with tempfile.TemporaryDirectory() as root, mock.patch.object(sys, 'platform', 'win32'):
            sdk = Path(root) / 'Android SDK'
            ndk = sdk / 'ndk' / 'current'
            ndk.mkdir(parents=True)
            for file in ('build-tools/36.0.0/apksigner.bat', 'llvm/libclang.dll', 'ffmpeg/lib/libavcodec.a'):
                path = sdk / file
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            inputs = dict(ANDROID_HOME=str(sdk), JAVA_HOME=root, NDK_HOME=str(ndk), RUSTC_WRAPPER='',
                          LIBCLANG_PATH=str(sdk / 'llvm'), FFMPEG_DIR=str(sdk / 'ffmpeg'))
            with mock.patch.object(env, 'mobile_ffmpeg', side_effect=AssertionError):
                built = env.cargo('android', inputs)
            self.assertEqual(built['FFMPEG_DIR'], inputs['FFMPEG_DIR'])
            self.assertEqual(built['ANDROID_NDK_HOME'], str(ndk))
            self.assertIn(f'--sysroot="{ndk.as_posix()}/toolchains/llvm/prebuilt/windows-x86_64/sysroot"',
                          built['BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android'])

    def test_set_variables_win_and_missing_ffmpeg_is_reported(self):
        with mock.patch.object(env, 'apple', return_value=True), \
                mock.patch.object(env, 'output', return_value=None):
            built = env.cargo('mac', {'FFMPEG_DIR': '/set', 'RUSTC_WRAPPER': 'none'})
            self.assertEqual((built['FFMPEG_DIR'], built['RUSTC_WRAPPER']), ('/set', 'none'))
            with self.assertRaisesRegex(env.Missing, 'brew install ffmpeg@8'):
                env.cargo('mac', {'RUSTC_WRAPPER': 'none'})

    def test_android_reports_incompatible_java_and_conflicting_gradle_directories(self):
        with tempfile.TemporaryDirectory() as root:
            (Path(root) / 'release').write_text('JAVA_VERSION="17.0.20"\n', encoding='utf-8')
            _, issues = env.android(dict(JAVA_HOME=root, ANDROID_USER_HOME=root, ANDROID_SDK_HOME=root))
            self.assertIn('JAVA_HOME points to Java 17', '\n'.join(issues))
            self.assertIn('unset ANDROID_SDK_HOME', '\n'.join(issues))

    def test_incomplete_wine_lists_every_missing_file(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(env.Missing) as raised:
                env.wine_dist({'ADV_WINE_DIST': root})
            self.assertEqual(len(raised.exception.problems), len(env.WINE_REQUIRED))

    def test_exports_name_only_what_changed(self):
        self.assertEqual(env.exports({'A': '1', 'B': 'x y'}, {'A': '1'}), "export B='x y'\n")

    def test_usage_without_a_platform(self):
        with mock.patch('sys.stderr'):
            self.assertEqual(env.main([]), 2)
            self.assertEqual(env.main(['mac', '--']), 2)


if __name__ == '__main__':
    unittest.main()
