/* Offload periodic registry branch formatting and disk writes off the execution
 * thread while keeping vendor/wine/server/registry.c unmodified (WINE-SRC-1). */

#include "config.h"
#include <stdint.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "object.h"
#include "file.h"
#include "handle.h"
#include "request.h"
#include "process.h"
#include "unicode.h"
#include "security.h"
#include "winternl.h"

typedef int (*hitode_registry_format_fn)( const unsigned char *snap, size_t snap_size,
                                          char **out_data, size_t *out_size,
                                          size_t *size_hint );

extern int hitode_registry_enqueue( int dir_fd, const char *filename, unsigned char *snap,
                                    size_t snap_size, unsigned int branch,
                                    hitode_registry_format_fn format );
extern void hitode_registry_wait( void );
extern unsigned int hitode_registry_take_failed( void );
extern void hitode_registry_saving( int active );

static void hitode_periodic_save( void *arg );
static struct timeout_user *hitode_registry_add_timeout_user(
    timeout_t when, timeout_callback func, void *private );

/* With the host headers already included, select Wine's x86 guest list in
 * init_supported_machines() on arm64 hosts too. Wine runs it again after
 * loading system.reg, before it creates the shared keys and directories. */
#pragma push_macro("__x86_64__")
#ifndef __x86_64__
#define __x86_64__ 1
#endif
#define add_timeout_user hitode_registry_add_timeout_user
#define flush_registry wine_flush_registry
#include "../../../vendor/wine/server/registry.c"
#undef flush_registry
#undef add_timeout_user
#pragma pop_macro("__x86_64__")

void hitode_init_machines(void)
{
    prefix_type = !strcmp( getenv( "WINEARCH" ), "win64" ) ? PREFIX_64BIT : PREFIX_32BIT;
    init_supported_machines();
    prefix_type = PREFIX_UNKNOWN;  /* allow an existing hive to select its architecture */
}

/* Phase 1 (adv-execution): capture a flat binary snapshot of the dirty hive's
 * raw UTF-16 names, value bytes, and timestamps in one pre-sized memcpy pass
 * with zero escaping, hex encoding, or decimal formatting.
 *
 * Phase 2 (registry_writer_thread): format the immutable binary snapshot into
 * Wine's exact .reg text format byte-for-byte identical to save_all_subkeys(),
 * then write and atomically rename on disk. */

enum snap_op
{
    SNAP_OP_END = 0,
    SNAP_OP_ENTER = 1,
    SNAP_OP_LEAVE = 2
};

#define SNAP_FLAG_BODY    0x01u
#define SNAP_FLAG_SYMLINK 0x02u
#define SNAP_FLAG_CLASS   0x04u
#define SNAP_FLAG_BASE    0x08u

struct byte_buf
{
    unsigned char *data;
    size_t len;
    size_t cap;
    int oom;
};

static size_t branch_snap_hint[MAX_SAVE_BRANCH_INFO];
static int periodic_next_branch;
static unsigned int periodic_retry_mask;
static const timeout_t stagger_period = 1 * -TICKS_PER_SEC;

static int byte_buf_init( struct byte_buf *buf, size_t initial_cap )
{
    if (initial_cap < 4096) initial_cap = 4096;
    buf->data = malloc( initial_cap );
    buf->len = 0;
    buf->cap = buf->data ? initial_cap : 0;
    buf->oom = buf->data == NULL;
    return !buf->oom;
}

static int byte_buf_grow( struct byte_buf *buf, size_t extra )
{
    size_t need, new_cap;
    unsigned char *new_data;

    if (buf->oom) return 0;
    if (extra > SIZE_MAX - buf->len)
    {
        buf->oom = 1;
        return 0;
    }
    need = buf->len + extra;
    new_cap = buf->cap ? buf->cap : 4096;
    while (new_cap < need)
    {
        if (new_cap > SIZE_MAX / 2)
        {
            new_cap = need;
            break;
        }
        new_cap *= 2;
    }
    new_data = realloc( buf->data, new_cap );
    if (!new_data)
    {
        buf->oom = 1;
        return 0;
    }
    buf->data = new_data;
    buf->cap = new_cap;
    return 1;
}

static inline int byte_buf_reserve( struct byte_buf *buf, size_t extra )
{
    if (buf->oom) return 0;
    if (extra <= buf->cap - buf->len) return 1;
    return byte_buf_grow( buf, extra );
}

static inline void snap_put_u8( struct byte_buf *buf, uint8_t v )
{
    if (!byte_buf_reserve( buf, 1 )) return;
    buf->data[buf->len++] = v;
}

static inline void snap_put_u32( struct byte_buf *buf, uint32_t v )
{
    if (!byte_buf_reserve( buf, sizeof(v) )) return;
    memcpy( buf->data + buf->len, &v, sizeof(v) );
    buf->len += sizeof(v);
}

static inline void snap_put_i64( struct byte_buf *buf, int64_t v )
{
    if (!byte_buf_reserve( buf, sizeof(v) )) return;
    memcpy( buf->data + buf->len, &v, sizeof(v) );
    buf->len += sizeof(v);
}

static inline void snap_put_bytes( struct byte_buf *buf, const void *src, size_t n )
{
    if (!n || !byte_buf_reserve( buf, n )) return;
    memcpy( buf->data + buf->len, src, n );
    buf->len += n;
}

static void snap_subkeys( struct byte_buf *buf, const struct key *key, const struct key *base )
{
    int i;
    int is_base = (key == base);
    int emit_body;
    uint8_t flags = 0;

    if (buf->oom || (key->flags & KEY_VOLATILE)) return;

    emit_body = (key->last_value >= 0) || (key->last_subkey == -1) ||
                (key->class != NULL) || ((key->flags & KEY_SYMLINK) != 0);
    if (emit_body) flags |= SNAP_FLAG_BODY;
    if (key->flags & KEY_SYMLINK) flags |= SNAP_FLAG_SYMLINK;
    if (key->class) flags |= SNAP_FLAG_CLASS;
    if (is_base) flags |= SNAP_FLAG_BASE;

    if (!byte_buf_reserve( buf, 2 + (is_base ? 0 : 4 + (size_t)key->obj.name->len) )) return;
    buf->data[buf->len++] = SNAP_OP_ENTER;
    buf->data[buf->len++] = flags;
    if (!is_base)
    {
        uint32_t nlen = key->obj.name->len;
        memcpy( buf->data + buf->len, &nlen, sizeof(nlen) );
        buf->len += sizeof(nlen);
        if (nlen)
        {
            memcpy( buf->data + buf->len, key->obj.name->name, nlen );
            buf->len += nlen;
        }
    }

    if (emit_body)
    {
        uint32_t nv = (key->last_value >= 0) ? (uint32_t)(key->last_value + 1) : 0;
        snap_put_i64( buf, (int64_t)key->modif );
        if (key->class)
        {
            snap_put_u32( buf, key->classlen );
            snap_put_bytes( buf, key->class, key->classlen );
        }
        snap_put_u32( buf, nv );
        for (i = 0; i <= key->last_value; i++)
        {
            const struct key_value *v = &key->values[i];
            uint32_t hdr[3] = { v->type, v->namelen, v->len };
            size_t total = sizeof(hdr) + (size_t)v->namelen + (size_t)v->len;
            if (!byte_buf_reserve( buf, total )) return;
            memcpy( buf->data + buf->len, hdr, sizeof(hdr) );
            buf->len += sizeof(hdr);
            if (v->namelen)
            {
                memcpy( buf->data + buf->len, v->name, v->namelen );
                buf->len += v->namelen;
            }
            if (v->len)
            {
                memcpy( buf->data + buf->len, v->data, v->len );
                buf->len += v->len;
            }
        }
    }

    for (i = 0; i <= key->last_subkey; i++)
    {
        snap_subkeys( buf, key->subkeys[i], base );
        if (buf->oom) return;
    }
    snap_put_u8( buf, SNAP_OP_LEAVE );
}

static int snapshot_branch_fast( const struct key *key, unsigned int branch,
                                 unsigned char **out_snap, size_t *out_size )
{
    struct byte_buf buf;
    const struct key *ancestors_inline[64];
    const struct key **ancestors = ancestors_inline;
    size_t depth = 0, cap = 64, i;
    const struct key *cur;
    size_t hint = (branch < MAX_SAVE_BRANCH_INFO && branch_snap_hint[branch])
                      ? branch_snap_hint[branch]
                      : 32768;

    for (cur = key; cur; cur = get_parent( cur ))
    {
        if (depth == cap)
        {
            size_t new_cap = cap * 2;
            const struct key **next = (ancestors == ancestors_inline)
                                          ? malloc( new_cap * sizeof(*next) )
                                          : realloc( ancestors, new_cap * sizeof(*next) );
            if (!next)
            {
                if (ancestors != ancestors_inline) free( ancestors );
                return 0;
            }
            if (ancestors == ancestors_inline)
                memcpy( next, ancestors_inline, depth * sizeof(*next) );
            ancestors = next;
            cap = new_cap;
        }
        ancestors[depth++] = cur;
    }

    if (!byte_buf_init( &buf, hint ))
    {
        if (ancestors != ancestors_inline) free( ancestors );
        return 0;
    }

    snap_put_u32( &buf, (uint32_t)prefix_type );
    snap_put_u32( &buf, (uint32_t)depth );
    for (i = depth; i > 0; i--)
    {
        const struct key *a = ancestors[i - 1];
        snap_put_u32( &buf, a->obj.name->len );
        snap_put_bytes( &buf, a->obj.name->name, a->obj.name->len );
    }
    if (ancestors != ancestors_inline) free( ancestors );

    snap_subkeys( &buf, key, key );
    snap_put_u8( &buf, SNAP_OP_END );

    if (buf.oom)
    {
        free( buf.data );
        return 0;
    }
    if (branch < MAX_SAVE_BRANCH_INFO)
        branch_snap_hint[branch] = buf.len + 4096;
    *out_snap = buf.data;
    *out_size = buf.len;
    return 1;
}

/* ---- Background formatter (pure snapshot consumer, touches zero server globals) ---- */

struct reg_buf
{
    char *data;
    size_t len;
    size_t cap;
    int oom;
};

static int reg_buf_init( struct reg_buf *buf, size_t initial_cap )
{
    if (initial_cap < 4096) initial_cap = 4096;
    buf->data = malloc( initial_cap );
    buf->len = 0;
    buf->cap = buf->data ? initial_cap : 0;
    buf->oom = buf->data == NULL;
    return !buf->oom;
}

static int reg_buf_grow( struct reg_buf *buf, size_t extra )
{
    size_t need, new_cap;
    char *new_data;

    if (buf->oom) return 0;
    if (extra > SIZE_MAX - buf->len)
    {
        buf->oom = 1;
        return 0;
    }
    need = buf->len + extra;
    new_cap = buf->cap ? buf->cap : 4096;
    while (new_cap < need)
    {
        if (new_cap > SIZE_MAX / 2)
        {
            new_cap = need;
            break;
        }
        new_cap *= 2;
    }
    new_data = realloc( buf->data, new_cap );
    if (!new_data)
    {
        buf->oom = 1;
        return 0;
    }
    buf->data = new_data;
    buf->cap = new_cap;
    return 1;
}

static inline int reg_buf_reserve( struct reg_buf *buf, size_t extra )
{
    if (buf->oom) return 0;
    if (extra <= buf->cap - buf->len) return 1;
    return reg_buf_grow( buf, extra );
}

static inline void reg_buf_put_char( struct reg_buf *buf, char ch )
{
    if (!reg_buf_reserve( buf, 1 )) return;
    buf->data[buf->len++] = ch;
}

static inline void reg_buf_put_bytes( struct reg_buf *buf, const char *src, size_t n )
{
    if (!n || !reg_buf_reserve( buf, n )) return;
    memcpy( buf->data + buf->len, src, n );
    buf->len += n;
}

#define reg_buf_put_lit( buf, lit ) reg_buf_put_bytes( (buf), (lit), sizeof(lit) - 1 )

static void reg_buf_put_u32_dec( struct reg_buf *buf, unsigned int val )
{
    char tmp[16];
    size_t n = 0;

    do
    {
        tmp[n++] = (char)('0' + (val % 10));
        val /= 10;
    } while (val);

    if (!reg_buf_reserve( buf, n )) return;
    while (n--) buf->data[buf->len++] = tmp[n];
}

static void reg_buf_put_hex_u32( struct reg_buf *buf, unsigned int val, int min_digits )
{
    static const char hex[16] = "0123456789abcdef";
    char tmp[8];
    int n = 0;

    do
    {
        tmp[n++] = hex[val & 0xf];
        val >>= 4;
    } while (val || n < min_digits);

    if (!reg_buf_reserve( buf, (size_t)n )) return;
    while (n--) buf->data[buf->len++] = tmp[n];
}

static inline int is_ascii_xdigit( uint16_t ch )
{
    return (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f') || (ch >= 'A' && ch <= 'F');
}

/* Exact match to vendor/wine/server/unicode.c:dump_strW(), reading unaligned UTF-16LE bytes. */
static int reg_buf_put_strW_bytes( struct reg_buf *buf, const unsigned char *raw,
                                   uint32_t byte_len, const char escape[2] )
{
    static const char escapes[32] = ".......abtnvfr.............e....";
    static const char hex[16] = "0123456789abcdef";
    size_t count = byte_len / sizeof(WCHAR);
    size_t start_len = buf->len;

    while (count)
    {
        size_t chunk = count < 1024 ? count : 1024;
        size_t i;
        char *dst;

        if (!reg_buf_reserve( buf, chunk * 6 )) return 0;
        dst = buf->data + buf->len;
        for (i = 0; i < chunk; i++, raw += sizeof(WCHAR), count--)
        {
            uint16_t ch;
            memcpy( &ch, raw, sizeof(ch) );
            if (ch >= 32 && ch <= 127)
            {
                if (ch == '\\' || ch == (unsigned char)escape[0] || ch == (unsigned char)escape[1])
                    *dst++ = '\\';
                *dst++ = (char)ch;
            }
            else if (ch > 127)
            {
                uint16_t next_ch = 0;
                if (count > 1) memcpy( &next_ch, raw + sizeof(WCHAR), sizeof(next_ch) );
                *dst++ = '\\';
                *dst++ = 'x';
                if (count > 1 && next_ch < 128 && is_ascii_xdigit( next_ch ))
                {
                    *dst++ = hex[(ch >> 12) & 0xf];
                    *dst++ = hex[(ch >> 8) & 0xf];
                    *dst++ = hex[(ch >> 4) & 0xf];
                    *dst++ = hex[ch & 0xf];
                }
                else
                {
                    if (ch >= 0x1000) *dst++ = hex[(ch >> 12) & 0xf];
                    if (ch >= 0x100) *dst++ = hex[(ch >> 8) & 0xf];
                    *dst++ = hex[(ch >> 4) & 0xf];
                    *dst++ = hex[ch & 0xf];
                }
            }
            else
            {
                uint16_t next_ch = 0;
                if (count > 1) memcpy( &next_ch, raw + sizeof(WCHAR), sizeof(next_ch) );
                *dst++ = '\\';
                if (escapes[ch] != '.')
                {
                    *dst++ = escapes[ch];
                }
                else if (count > 1 && next_ch >= '0' && next_ch <= '7')
                {
                    *dst++ = (char)('0' + ((ch >> 6) & 7));
                    *dst++ = (char)('0' + ((ch >> 3) & 7));
                    *dst++ = (char)('0' + (ch & 7));
                }
                else
                {
                    if (ch >= 8) *dst++ = (char)('0' + ((ch >> 3) & 7));
                    *dst++ = (char)('0' + (ch & 7));
                }
            }
        }
        buf->len = (size_t)(dst - buf->data);
    }
    return (int)(buf->len - start_len);
}

static void reg_buf_put_value_raw( struct reg_buf *buf, uint32_t type,
                                   const unsigned char *name, uint32_t namelen,
                                   const unsigned char *data, uint32_t len )
{
    static const char hex[16] = "0123456789abcdef";
    uint32_t i, dw;
    int count;

    if (namelen)
    {
        reg_buf_put_char( buf, '\"' );
        count = 1 + reg_buf_put_strW_bytes( buf, name, namelen, "\"\"" );
        reg_buf_put_lit( buf, "\"=" );
        count += 2;
    }
    else
    {
        reg_buf_put_lit( buf, "@=" );
        count = 2;
    }

    switch (type)
    {
    case REG_SZ:
    case REG_EXPAND_SZ:
    case REG_MULTI_SZ:
        if (len < sizeof(WCHAR)) break;
        if (len % sizeof(WCHAR)) break;
        {
            uint16_t last_ch;
            memcpy( &last_ch, data + len - sizeof(WCHAR), sizeof(last_ch) );
            if (last_ch != 0) break;
        }
        if (type != REG_SZ)
        {
            reg_buf_put_lit( buf, "str(" );
            reg_buf_put_hex_u32( buf, type, 1 );
            reg_buf_put_lit( buf, "):" );
        }
        reg_buf_put_char( buf, '\"' );
        reg_buf_put_strW_bytes( buf, data, len - (uint32_t)sizeof(WCHAR), "\"\"" );
        reg_buf_put_lit( buf, "\"\n" );
        return;

    case REG_DWORD:
        if (len != sizeof(dw)) break;
        memcpy( &dw, data, sizeof(dw) );
        reg_buf_put_lit( buf, "dword:" );
        reg_buf_put_hex_u32( buf, dw, 8 );
        reg_buf_put_char( buf, '\n' );
        return;
    }

    if (type == REG_BINARY)
    {
        reg_buf_put_lit( buf, "hex:" );
        count += 4;
    }
    else
    {
        size_t before = buf->len;
        reg_buf_put_lit( buf, "hex(" );
        reg_buf_put_hex_u32( buf, type, 1 );
        reg_buf_put_lit( buf, "):" );
        count += (int)(buf->len - before);
    }

    if (!len)
    {
        reg_buf_put_char( buf, '\n' );
        return;
    }
    if (!reg_buf_reserve( buf, (size_t)len * 4 + 16 )) return;
    {
        char *dst = buf->data + buf->len;
        for (i = 0; i < len; i++)
        {
            unsigned char b = data[i];
            *dst++ = hex[b >> 4];
            *dst++ = hex[b & 0xf];
            count += 2;
            if (i < len - 1)
            {
                *dst++ = ',';
                if (++count > 76)
                {
                    *dst++ = '\\';
                    *dst++ = '\n';
                    *dst++ = ' ';
                    *dst++ = ' ';
                    count = 2;
                }
            }
        }
        *dst++ = '\n';
        buf->len = (size_t)(dst - buf->data);
    }
}

struct snap_reader
{
    const unsigned char *p;
    const unsigned char *end;
    int err;
};

static inline uint8_t snap_get_u8( struct snap_reader *r )
{
    if (r->err || (size_t)(r->end - r->p) < 1)
    {
        r->err = 1;
        return 0;
    }
    return *r->p++;
}

static inline uint32_t snap_get_u32( struct snap_reader *r )
{
    uint32_t v = 0;
    if (r->err || (size_t)(r->end - r->p) < sizeof(v))
    {
        r->err = 1;
        return 0;
    }
    memcpy( &v, r->p, sizeof(v) );
    r->p += sizeof(v);
    return v;
}

static inline int64_t snap_get_i64( struct snap_reader *r )
{
    int64_t v = 0;
    if (r->err || (size_t)(r->end - r->p) < sizeof(v))
    {
        r->err = 1;
        return 0;
    }
    memcpy( &v, r->p, sizeof(v) );
    r->p += sizeof(v);
    return v;
}

static inline const unsigned char *snap_get_slice( struct snap_reader *r, uint32_t len )
{
    const unsigned char *ptr;
    if (r->err || (size_t)(r->end - r->p) < (size_t)len)
    {
        r->err = 1;
        return NULL;
    }
    ptr = r->p;
    r->p += len;
    return ptr;
}

static int format_branch_snapshot( const unsigned char *snap, size_t snap_size,
                                   char **out_data, size_t *out_size, size_t *size_hint )
{
    struct snap_reader r = { snap, snap + snap_size, 0 };
    struct reg_buf buf, path;
    size_t marks_inline[64];
    size_t *marks = marks_inline;
    size_t depth = 0, marks_cap = 64;
    uint32_t ptype, root_depth, i;
    size_t hint = (size_hint && *size_hint) ? *size_hint : (snap_size * 2 + 4096);

    if (!reg_buf_init( &buf, hint )) return 0;
    if (!reg_buf_init( &path, 4096 ))
    {
        free( buf.data );
        return 0;
    }

    ptype = snap_get_u32( &r );
    root_depth = snap_get_u32( &r );
    reg_buf_put_lit( &buf, "WINE REGISTRY Version 2\n;; All keys relative to " );
    for (i = 0; i < root_depth; i++)
    {
        uint32_t nlen = snap_get_u32( &r );
        const unsigned char *nbytes = snap_get_slice( &r, nlen );
        if (r.err) break;
        if (i > 0) reg_buf_put_lit( &buf, "\\\\" );
        reg_buf_put_strW_bytes( &buf, nbytes, nlen, "[]" );
    }
    reg_buf_put_char( &buf, '\n' );
    switch ((enum prefix_type)ptype)
    {
    case PREFIX_32BIT:
        reg_buf_put_lit( &buf, "\n#arch=win32\n" );
        break;
    case PREFIX_64BIT:
        reg_buf_put_lit( &buf, "\n#arch=win64\n" );
        break;
    default:
        break;
    }

    while (!r.err && !buf.oom && !path.oom)
    {
        uint8_t op = snap_get_u8( &r );
        if (r.err || op == SNAP_OP_END) break;
        if (op == SNAP_OP_LEAVE)
        {
            if (depth == 0)
            {
                r.err = 1;
                break;
            }
            path.len = marks[--depth];
            continue;
        }
        if (op != SNAP_OP_ENTER)
        {
            r.err = 1;
            break;
        }
        {
            uint8_t flags = snap_get_u8( &r );
            int is_base = (flags & SNAP_FLAG_BASE) != 0;
            if (depth == marks_cap)
            {
                size_t new_cap = marks_cap * 2;
                size_t *next = (marks == marks_inline)
                                   ? malloc( new_cap * sizeof(*next) )
                                   : realloc( marks, new_cap * sizeof(*next) );
                if (!next)
                {
                    buf.oom = 1;
                    break;
                }
                if (marks == marks_inline)
                    memcpy( next, marks_inline, depth * sizeof(*next) );
                marks = next;
                marks_cap = new_cap;
            }
            marks[depth] = path.len;
            if (!is_base)
            {
                uint32_t nlen = snap_get_u32( &r );
                const unsigned char *nbytes = snap_get_slice( &r, nlen );
                if (r.err) break;
                if (depth > 1) reg_buf_put_lit( &path, "\\\\" );
                reg_buf_put_strW_bytes( &path, nbytes, nlen, "[]" );
            }
            depth++;
            if (flags & SNAP_FLAG_BODY)
            {
                timeout_t modif = (timeout_t)snap_get_i64( &r );
                uint32_t nv;
                if (r.err) break;
                reg_buf_put_lit( &buf, "\n[" );
                if (!is_base) reg_buf_put_bytes( &buf, path.data, path.len );
                reg_buf_put_lit( &buf, "] " );
                reg_buf_put_u32_dec( &buf, (unsigned int)((modif - ticks_1601_to_1970) / TICKS_PER_SEC) );
                reg_buf_put_lit( &buf, "\n#time=" );
                reg_buf_put_hex_u32( &buf, (unsigned int)(modif >> 32), 1 );
                reg_buf_put_hex_u32( &buf, (unsigned int)modif, 8 );
                reg_buf_put_char( &buf, '\n' );
                if (flags & SNAP_FLAG_CLASS)
                {
                    uint32_t clen = snap_get_u32( &r );
                    const unsigned char *cbytes = snap_get_slice( &r, clen );
                    if (r.err) break;
                    reg_buf_put_lit( &buf, "#class=\"" );
                    reg_buf_put_strW_bytes( &buf, cbytes, clen, "\"\"" );
                    reg_buf_put_lit( &buf, "\"\n" );
                }
                if (flags & SNAP_FLAG_SYMLINK) reg_buf_put_lit( &buf, "#link\n" );
                nv = snap_get_u32( &r );
                for (i = 0; i < nv; i++)
                {
                    uint32_t vtype = snap_get_u32( &r );
                    uint32_t vnamelen = snap_get_u32( &r );
                    uint32_t vlen = snap_get_u32( &r );
                    const unsigned char *vname = snap_get_slice( &r, vnamelen );
                    const unsigned char *vdata = snap_get_slice( &r, vlen );
                    if (r.err) break;
                    reg_buf_put_value_raw( &buf, vtype, vname, vnamelen, vdata, vlen );
                }
            }
        }
    }

    if (marks != marks_inline) free( marks );
    free( path.data );

    if (r.err || buf.oom || path.oom || depth != 0)
    {
        free( buf.data );
        return 0;
    }
    if (size_hint) *size_hint = buf.len + 4096;
    *out_data = buf.data;
    *out_size = buf.len;
    return 1;
}

/* Test helper: compares snapshot + background formatter output byte-for-byte
 * against Wine's unmodified save_all_subkeys() on the live branch. */
int hitode_registry_verify_parity( unsigned int branch )
{
    unsigned char *snap = NULL;
    size_t snap_size = 0;
    char *async_text = NULL;
    size_t async_size = 0;
    char *sync_text = NULL;
    size_t sync_size = 0;
    size_t hint = 0;
    FILE *mem;
    int match = 0;

    if (branch >= (unsigned int)save_branch_count) return 0;
    if (!snapshot_branch_fast( save_branch_info[branch].key, branch, &snap, &snap_size ))
        return 0;
    if (!format_branch_snapshot( snap, snap_size, &async_text, &async_size, &hint ))
    {
        free( snap );
        return 0;
    }
    free( snap );

    mem = open_memstream( &sync_text, &sync_size );
    if (!mem)
    {
        free( async_text );
        return 0;
    }
    save_all_subkeys( save_branch_info[branch].key, mem );
    if (fclose( mem ) == 0 && sync_size == async_size &&
        (sync_size == 0 || memcmp( sync_text, async_text, sync_size ) == 0))
    {
        match = 1;
    }
    free( sync_text );
    free( async_text );
    return match;
}

static int save_branch_sync_fallback( struct key *key, const char *filename )
{
    int ret = 0;

    if (fchdir( config_dir_fd ) == -1) return 0;
    hitode_registry_saving( 1 );
    ret = save_branch( key, filename );
    hitode_registry_saving( 0 );
    if (fchdir( server_dir_fd ) == -1)
        fatal_error( "chdir to server dir: %s\n", strerror( errno ) );
    return ret;
}

static int save_branch_async( struct key *key, const char *filename, unsigned int branch, int force )
{
    unsigned char *snap = NULL;
    size_t snap_size = 0;

    if (!force && !(key->flags & KEY_DIRTY))
    {
        if (debug_level > 1) dump_operation( key, NULL, "Not saving clean" );
        return 1;
    }

    if (debug_level > 1)
    {
        fprintf( stderr, "%s: ", filename );
        dump_operation( key, NULL, "saving" );
    }
    if (!snapshot_branch_fast( key, branch, &snap, &snap_size )) return 0;
    if (!hitode_registry_enqueue( config_dir_fd, filename, snap, snap_size, branch,
                                  format_branch_snapshot ))
    {
        free( snap );
        return 0;
    }
    make_clean( key );
    return 1;
}

static int any_branch_needs_save( unsigned int retry_mask )
{
    int i;
    for (i = 0; i < save_branch_count; i++)
    {
        if ((save_branch_info[i].key->flags & KEY_DIRTY) || (retry_mask & (1u << i)))
            return 1;
    }
    return 0;
}

static void hitode_periodic_save( void *arg )
{
    int n;

    (void)arg;
    periodic_retry_mask |= hitode_registry_take_failed();
    save_timeout_user = NULL;

    /* Stagger periodic saves to at most one dirty branch per tick so multiple
     * modified hives never pile up in the same execution slice. */
    for (n = 0; n < save_branch_count; n++)
    {
        int i = (periodic_next_branch + n) % save_branch_count;
        int force = (periodic_retry_mask & (1u << i)) != 0;
        if (!(save_branch_info[i].key->flags & KEY_DIRTY) && !force) continue;
        if (save_branch_async( save_branch_info[i].key, save_branch_info[i].filename,
                               (unsigned int)i, force ))
        {
            periodic_retry_mask &= ~(1u << i);
        }
        else if (force)
        {
            save_branch_info[i].key->flags |= KEY_DIRTY;
        }
        periodic_next_branch = (i + 1) % save_branch_count;
        break;
    }

    if (any_branch_needs_save( periodic_retry_mask ))
        save_timeout_user = add_timeout_user( stagger_period, hitode_periodic_save, NULL );
    else
        set_periodic_save_timer();
}

static struct timeout_user *hitode_registry_add_timeout_user(
    timeout_t when, timeout_callback func, void *private )
{
    if (func == periodic_save) func = hitode_periodic_save;
    return add_timeout_user( when, func, private );
}

void flush_registry( void )
{
    int i;
    unsigned int failed = periodic_retry_mask | hitode_registry_take_failed();
    unsigned int sync_mask = 0;

    periodic_retry_mask = 0;
    for (i = 0; i < save_branch_count; i++)
    {
        struct key *key = save_branch_info[i].key;
        int force = (failed & (1u << i)) != 0;
        if (!(key->flags & KEY_DIRTY) && !force) continue;
        if (!save_branch_async( key, save_branch_info[i].filename, (unsigned int)i, force ))
        {
            if (force) key->flags |= KEY_DIRTY;
            sync_mask |= (1u << i);
        }
    }
    /* Wait for every in-flight background write before any synchronous
     * fallback so an older background rename cannot overwrite a newer hive. */
    hitode_registry_wait();
    sync_mask |= hitode_registry_take_failed();
    for (i = 0; i < save_branch_count; i++)
    {
        struct key *key;
        if (!(sync_mask & (1u << i))) continue;
        key = save_branch_info[i].key;
        key->flags |= KEY_DIRTY;
        if (!save_branch_sync_fallback( key, save_branch_info[i].filename ))
        {
            fprintf( stderr, "wineserver: could not save registry branch to %s",
                     save_branch_info[i].filename );
            perror( " " );
        }
    }
}
