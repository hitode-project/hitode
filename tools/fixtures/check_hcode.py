"""Check Hitode's x86 H-Code fixtures against a local LunaTranslator checkout.

From an x86 MSVC developer prompt, run
    python tools/fixtures/check_hcode.py PATH_TO_LUNATRANSLATOR

The baseline is 1cafa7beee2548a8ad82ff26151bab092378fc88. Compile only the
upstream PC parser and message types in a temporary directory. A difference
calls for reviewing the lowering in adv-shell before updating the fixtures.
"""
import difflib
from pathlib import Path
import subprocess
import sys
import tempfile

CASES = Path(__file__).resolve().parents[2] / 'crates/adv-shell/tests/probe/hcode.tsv'


def section(path, start, stop):
    text = path.read_text(encoding='utf-8-sig')
    first = text.index(start)
    return text[first:text.index(stop, first)]


def reference(root):
    include = root / 'include'
    return r'''
#include <windows.h>
#include <cstdint>
#include <cstdio>
#include <optional>
#include <regex>
#include <string>
struct hook_context;
static bool endWith(const std::wstring& s, const std::wstring& t) {
    return s.size() >= t.size() && s.compare(s.size()-t.size(), t.size(), t) == 0;
}
static std::string wcasta(const std::wstring& s) {
    std::string value;
    for (wchar_t c : s) value += static_cast<char>(c);
    return value;
}
''' + section(include / 'const.h', 'enum', 'enum HookFontType') + section(
        include / 'types.h', '#define ALIGNPTR', 'struct SearchParam') + section(
        include / 'types.h', 'struct TextOutput_T', 'struct TextBuffer') + section(
        root / 'LunaHook/hookcode.cpp', 'std::optional<HookParam> ParseHCode',
        'std::optional<HookParam> ParseECode') + r'''
int wmain(int argc, wchar_t **argv) {
    static_assert(sizeof(void*) == 4, "use the x86 developer prompt");
    for (int i = 1; i < argc; ++i) {
        auto p = ParseHCode(std::wstring(L"H") + argv[i] + L"@0");
        if (!p) return 1;
        auto bit = [&](int flag) { return int(bool(p->type & flag)); };
        auto codec = bit(CODEC_UTF16) ? "utf16" : bit(CODEC_UTF32) ? "utf32" :
                     bit(CODEC_UTF8) ? "utf8" : bit(CODEC_ANSI_BE) ? "be" : "ansi";
        printf("%ls\t%s\t%d\t%d\t%d\t%d\t%u\t%d\t%d\t%d\t%d\t%d\t%u\n",
               argv[i], codec, bit(USING_STRING), bit(FULL_STRING), p->offset,
               bit(DATA_INDIRECT), p->padding, p->index, bit(NO_CONTEXT),
               bit(USING_SPLIT), p->split, p->codepage, unsigned(TEXT_BUFFER_SIZE));
    }
}
'''


def main(checkout):
    expected = CASES.read_text().splitlines()[1:]
    codes = [line.split('\t')[0] for line in expected]
    with tempfile.TemporaryDirectory() as temp:
        source = Path(temp) / 'reference.cpp'
        source.write_text(reference(checkout / 'src/NativeImpl/LunaHook'), encoding='utf-8')
        subprocess.run(['cl', '/nologo', '/std:c++17', '/utf-8', '/EHsc', '/MT', source.name],
                       cwd=temp, check=True)
        actual = subprocess.check_output([str(source.with_suffix('.exe')), *codes], text=True).splitlines()
    if actual != expected:
        print('\n'.join(difflib.unified_diff(expected, actual, 'Hitode', 'LunaHook', lineterm='')))
        return 1
    print(f'{len(codes)} x86 H-Codes match LunaHook')
    return 0


if __name__ == '__main__':
    sys.exit(main(Path(sys.argv[1])))
