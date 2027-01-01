#include "guest.h"

std::vector<std::wstring> checkFileHelperVector;

std::string LoadResData(LPCWSTR name, LPCWSTR type) {
    const auto module = reinterpret_cast<HMODULE>(&__ImageBase);
    const auto resource = FindResourceW(module, name, type);
    if (!resource) return {};
    const auto bytes = static_cast<const char *>(LockResource(LoadResource(module, resource)));
    if (!bytes) return {};
    // Compound mappings split on LF even in a Windows checkout.
    std::string text(bytes, SizeofResource(module, resource));
    text.erase(std::remove(text.begin(), text.end(), '\r'), text.end());
    return text;
}

std::wstring LoadResCharSet(LPCWSTR name) {
    auto text = StringToWideString(LoadResData(name, L"CHARSET"));
    text.erase(std::remove(text.begin(), text.end(), L'\n'), text.end());
    return text;
}

static DynamicShiftJISCodec codec(SHIFT_JIS);
DynamicShiftJISCodec *dynamiccodec = &codec;

namespace {
struct Entry {
    DWORD id;
    uintptr_t address;
    int offset, index;
    uintptr_t padding;
    int split;
    DWORD revision;
    int length_offset;
    DWORD codepage, flags;
    const char *name;

    // Win64 aligns the pointers on eight-byte boundaries. Ignore the gaps.
    auto fields() const {
        return std::tie(id, address, offset, index, padding, split, revision, length_offset,
                        codepage, flags, name);
    }
};
struct Registry {
    DWORD magic, revision, count;
    Entry *entries;
};
struct Reading {
    const BYTE *data;
    DWORD size, flags, codepage;
    uintptr_t context, split;
};
#ifdef _WIN64
constexpr DWORD magic = 0x3641484c;
static_assert(regoffset(rax) == -16 && regoffset(rcx) == -32 && regoffset(r15) == -136);
static_assert(sizeof(Entry) == 64 && sizeof(Registry) == 24 && sizeof(Reading) == 40);
static_assert(offsetof(Entry, address) == 8 && offsetof(Entry, padding) == 24 &&
              offsetof(Entry, name) == 56 && offsetof(Registry, entries) == 16 &&
              offsetof(Reading, context) == 24);
#else
constexpr DWORD magic = 0x3241484c;
static_assert(regoffset(eax) == -8 && regoffset(edi) == -36);
static_assert(sizeof(Entry) == 44 && sizeof(Registry) == 16 && sizeof(Reading) == 24);
#endif

// Upstream engine callbacks share mutable HookParams and filter state.
// They may register another hook synchronously while holding this lock.
std::mutex engine;
Entry entries[MAX_HOOK];
Registry registry{magic, 0, 0, entries};
struct Source {
    HookParam hp;
    std::vector<BYTE> previous;
};
std::deque<Source> sources;
bool triggering = false;

constexpr DWORD callback = 1 << 9;
constexpr DWORD polling = 1 << 10;

DWORD flags(const HookParam &hp) {
    const auto type = hp.type;
    DWORD result = type & CODEC_UTF16 ? 3 : type & CODEC_UTF32 ? 4 :
                   type & CODEC_UTF8 ? 2 : type & CODEC_ANSI_BE ? 1 : 0;
    if (type & DIRECT_READ) result |= polling | callback;
    if (type & USING_STRING) result |= 1 << 3;
    if (type & FULL_STRING) result |= 1 << 4;
    if (type & NO_CONTEXT) result |= 1 << 5;
    if (type & DATA_INDIRECT) result |= 1 << 6;
    if (type & USING_SPLIT) result |= 1 << 7;
    if (type & SPLIT_INDIRECT) result |= 1 << 8;
    if (hp.text_fun || hp.filter_fun || hp.lineSeparator || triggering ||
        hp.jittype == JITTYPE::UNITY ||
        type & (FIXING_SPLIT | HOOK_RETURN | HOOK_EMPTY | CSHARP_STRING | SPLIT_INDIRECT))
        result |= callback;
    return result;
}

void publish(DWORD i, uintptr_t address, bool registration = false) {
    const auto &hp = sources[i].hp;
    Entry entry{i + 1, address, hp.offset, hp.index, hp.padding, hp.split, entries[i].revision,
                hp.length_offset, hp.codepage, flags(hp), hp.name};
    if (!registration && entries[i].fields() == entry.fields()) return;
    entry.revision = ++registry.revision;
    entries[i] = entry;
    if (registry.count == i) ++registry.count;
}

// A trigger may be set after registration. Only keep declarative hooks on
// the guest callback path while the trigger still needs to inspect them.
void syncTrigger() {
    const bool active = trigger_fun.load() != nullptr;
    if (active == triggering) return;
    triggering = active;
    for (DWORD i = 0; i < registry.count; ++i) publish(i, entries[i].address);
}

uintptr_t addressOf(const HookParam &hp) {
    uintptr_t address = static_cast<uintptr_t>(hp.address);
    if (!(hp.type & MODULE_OFFSET)) return address;
    HMODULE module = GetModuleHandleW(hp.module);
    if (!module) return 0;
    if (!(hp.type & FUNCTION_OFFSET)) return address + reinterpret_cast<uintptr_t>(module);
    auto ordinal = atoi(hp.function);
    auto symbol = GetProcAddress(module, ordinal ? MAKEINTRESOURCEA(ordinal) : hp.function);
    return symbol ? address + reinterpret_cast<uintptr_t>(symbol) : 0;
}
}

// Record observation points without installing native hooks or modifying code.
bool NewHook(HookParam hp, LPCSTR name) {
    if (hp.jittype != JITTYPE::PC && hp.jittype != JITTYPE::UNITY) return false;
    if (hp.type & DIRECT_READ) hp.type |= FULL_STRING | NO_CONTEXT;
    const uintptr_t address = addressOf(hp);
    if (!address) return false;
    if (name && *name) strncpy_s(hp.name, name, _TRUNCATE);
    if (hp.type & FULL_STRING) hp.type |= USING_STRING;
    DWORD i = 0;
    while (i < registry.count && entries[i].address != address) ++i;
    if (i == MAX_HOOK) return false;
    if (i == registry.count) {
        sources.push_back({hp, {}});
    } else {
        if (memcmp(&sources[i].hp, &hp, sizeof hp) == 0) return true;
        sources[i].hp = hp;
        sources[i].previous.clear();
    }
    // A replacement can change only the pointed-to name or callback.
    publish(i, address, true);
    return true;
}

void HIJACK();

extern "C" __declspec(dllexport) const Registry *__cdecl HitodeAttach() {
    std::lock_guard lock(engine);
    HIJACK(); // The upstream collector runs once per loaded module.
    for (auto &source : sources) source.previous.clear();
    syncTrigger();
    return &registry;
}

namespace {
struct Frame {
    hook_context context;
    uintptr_t arguments[127]; // Waffle reads a split at ESP + 0x1e8.
};

bool snapshot(Frame &frame, const uintptr_t *regs) {
    auto &c = frame.context;
#ifdef _WIN64
    c.rax = regs[0];
    c.rcx = regs[1];
    c.rdx = regs[2];
    c.rbx = regs[3];
    c.rsp = regs[4];
    c.rbp = regs[5];
    c.rsi = regs[6];
    c.rdi = regs[7];
    c.r8 = regs[8];
    c.r9 = regs[9];
    c.r10 = regs[10];
    c.r11 = regs[11];
    c.r12 = regs[12];
    c.r13 = regs[13];
    c.r14 = regs[14];
    c.r15 = regs[15];
    c.eflags = regs[16];
#else
    c.eax = regs[0];
    c.ecx = regs[1];
    c.edx = regs[2];
    c.ebx = regs[3];
    c.esp = regs[4];
    c.ebp = regs[5];
    c.esi = regs[6];
    c.edi = regs[7];
    c.eflags = c._eflags = regs[8];
#endif

    const auto stack = reinterpret_cast<const void *>(regs[4]);
    MEMORY_BASIC_INFORMATION info;
    if (!VirtualQuery(stack, &info, sizeof(info)) || info.State != MEM_COMMIT ||
        info.Protect & (PAGE_GUARD | PAGE_NOACCESS)) return false;
    const auto available = info.RegionSize - (regs[4] - reinterpret_cast<uintptr_t>(info.BaseAddress));
    memcpy(c.base, stack, min(available, sizeof(Frame) - offsetof(hook_context, base)));
    return available >= sizeof(uintptr_t);
}

size_t terminatedBytes(uint64_t type, uintptr_t value) {
    if (type & CODEC_UTF16)
        return 2 * strnlenEx(reinterpret_cast<const wchar_t *>(value), TEXT_BUFFER_SIZE);
    if (type & CODEC_UTF32)
        return 4 * strnlenEx(reinterpret_cast<const char32_t *>(value), TEXT_BUFFER_SIZE);
    return strnlen(reinterpret_cast<const char *>(value), TEXT_BUFFER_SIZE);
}

size_t byteCount(const HookParam &hp, const hook_context &context, uintptr_t value) {
    const auto type = hp.type;
    if (!(type & USING_STRING)) {
        if (type & CODEC_UTF16) return 2;
        if (type & CODEC_UTF32) return 4;
        if (type & CODEC_UTF8) return utf8charlen(reinterpret_cast<const char *>(&value));
        const auto lead = type & CODEC_ANSI_BE ? value >> 8 : value;
        return IsDBCSLeadByteEx(hp.codepage ? hp.codepage : SHIFT_JIS, BYTE(lead)) ? 2 : 1;
    }
    if (!value) return 0;
    const int length = hp.length_offset ? static_cast<int>(context.stack[hp.length_offset]) : -1;
    if (length != -1) {
        const int width = type & CODEC_UTF16 ? 2 : type & CODEC_UTF32 ? 4 : 1;
        return length > 0 ? min(length, TEXT_BUFFER_SIZE / width) * width : 0;
    }
    return terminatedBytes(type, value);
}

// Results remain valid until the next read on this guest thread. Other
// threads can enter the engine after the call returns and releases its lock.
thread_local BYTE data[TEXT_BUFFER_SIZE + sizeof(DWORD)];
thread_local Reading reading;

const Reading *readDirect(DWORD index) {
    auto &source = sources[index];
    auto &hp = source.hp;
    TextBuffer buffer{data, 0};
    if (hp.text_fun) {
        // A waiter can add a hook without producing any text.
        uintptr_t split = 0;
        hp.text_fun(nullptr, &hp, &buffer, &split);
    } else {
        const auto address = entries[index].address;
        buffer.from(address, terminatedBytes(hp.type, address));
    }
    if (!buffer.size || buffer.size > TEXT_BUFFER_SIZE) return nullptr;
    auto &previous = source.previous;
    if (previous.size() == buffer.size && !memcmp(previous.data(), data, buffer.size))
        return nullptr;
    previous.assign(data, data + buffer.size);
    memset(data + buffer.size, 0, sizeof(DWORD));
    if (hp.filter_fun) hp.filter_fun(&buffer, &hp);
    if (!buffer.size || buffer.size > TEXT_BUFFER_SIZE) return nullptr;
    reading = {data, static_cast<DWORD>(buffer.size), flags(hp), hp.codepage, 0, 0};
    return &reading;
}

const Reading *readText(DWORD index, hook_context &context) {
    auto &hp = sources[index].hp;
    if (auto trigger = trigger_fun.exchange(nullptr)) {
        if (!trigger(reinterpret_cast<void *>(entries[index].address), &context))
            trigger_fun = trigger;
    }
    if (hp.type & HOOK_RETURN) {
        HookParam next = hp;
        next.address = context.retaddr;
        next.type &= ~(HOOK_RETURN | MODULE_OFFSET | FUNCTION_OFFSET);
        next.function[0] = 0;
        next.module[0] = 0;
        strncat_s(next.name, "_Return", _TRUNCATE);
        hp.type = HOOK_EMPTY;
        NewHook(next, nullptr);
        return nullptr;
    }
    if (hp.type & HOOK_EMPTY) return nullptr;

    TextBuffer buffer{data, 0};
    uintptr_t split = 0;
    uintptr_t value = 0;
    const auto text = hp.text_fun;
    const bool managed = hp.type & CSHARP_STRING;
    if (text) {
        text(&context, &hp, &buffer, &split);
    } else if (managed) {
        auto str = g_monoil2cpp->get_string(reinterpret_cast<void *>(context.argof(hp.offset, hp)));
        if (!str) return nullptr;
        buffer.from(*str);
    } else {
        if (hp.type & FIXING_SPLIT) {
            split = FIXED_SPLIT_VALUE;
        } else if (hp.type & USING_SPLIT) {
            split = context.offset(hp.split, hp);
            if (hp.type & SPLIT_INDIRECT)
                split = *reinterpret_cast<const uintptr_t *>(split + hp.split_index);
        }
        value = hp.jittype == JITTYPE::UNITY ? context.argof(hp.offset, hp)
                                              : context.offset(hp.offset, hp);
        if (hp.type & DATA_INDIRECT)
            value = *reinterpret_cast<const uintptr_t *>(value + hp.index);
        value += hp.padding;
        buffer.size = byteCount(hp, context, value);
    }
    if (!buffer.size || buffer.size > TEXT_BUFFER_SIZE) return nullptr;
    if (hp.type & USING_CHAR || (!text && !(hp.type & USING_STRING))) {
        if (text) memcpy(&value, data, sizeof(value));
        if (hp.type & CODEC_ANSI_BE && (value & 0xff00)) value = _byteswap_ushort(WORD(value));
        memcpy(data, &value, sizeof(value));
    } else if (!text && !managed) {
        memcpy(data, reinterpret_cast<const void *>(value), buffer.size);
    }
    memset(data + buffer.size, 0, sizeof(DWORD));
    if (hp.isAscii() && buffer.size == 2 && data[0] == 0x81 &&
        (data[1] == 0xa4 || data[1] == 0xa5)) return nullptr;
    if (hp.filter_fun) hp.filter_fun(&buffer, &hp);
    if (!buffer.size || buffer.size > TEXT_BUFFER_SIZE ||
        std::all_of(data, data + buffer.size, [](BYTE b) { return !b; })) return nullptr;
    if (hp.lineSeparator) {
        if (hp.type & CODEC_UTF16) {
            StringCharReplacer(&buffer, hp.lineSeparator, wcslen(hp.lineSeparator), L'\n');
        } else if (!(hp.type & CODEC_UTF32)) {
            const auto separator = wcasta(hp.lineSeparator);
            StringCharReplacer(&buffer, separator.c_str(), separator.size(), '\n');
        }
    }
    const uintptr_t caller = hp.type & (NO_CONTEXT | FIXING_SPLIT) ? 0 : context.retaddr;
    reading = {data, static_cast<DWORD>(buffer.size), flags(hp), hp.codepage, caller, split};
    return &reading;
}

const Reading *readGuarded(DWORD index, const uintptr_t *regs) {
    __try {
        if (sources[index].hp.type & DIRECT_READ) return regs ? nullptr : readDirect(index);
        if (!regs) return nullptr;
        Frame frame{};
        return snapshot(frame, regs) ? readText(index, frame.context) : nullptr;
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        return nullptr;
    }
}
}

extern "C" __declspec(dllexport) const Reading *__cdecl HitodeRead(DWORD id, const uintptr_t *regs) {
    std::lock_guard lock(engine);
    if (!id || id > registry.count) return nullptr;
    const DWORD index = id - 1;
    const auto result = readGuarded(index, regs);
    syncTrigger();
    // A one-shot text callback can change its own offsets and remove itself.
    publish(index, entries[index].address);
    return result;
}
