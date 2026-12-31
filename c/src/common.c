#define _GNU_SOURCE
#include "common.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <unistd.h>

/* ── Buf ──────────────────────────────────────────────────────────────────── */

void buf_init(Buf *b, size_t initial_cap) {
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
    b->oom = false;
    if (initial_cap > 0) {
        b->data = malloc(initial_cap);
        if (b->data) {
            b->cap = initial_cap;
        } else {
            b->oom = true;
        }
    }
}

void buf_free(Buf *b) {
    free(b->data);
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
}

void buf_clear(Buf *b) {
    b->len = 0;
}

void buf_reserve(Buf *b, size_t extra) {
    if (b->oom) return;
    if (extra > SIZE_MAX - b->len - 1) {
        b->oom = true;
        return;
    }
    size_t needed = b->len + extra + 1;
    if (needed <= b->cap) return;
    size_t new_cap = b->cap ? b->cap : 64;
    while (new_cap < needed) {
        if (new_cap > SIZE_MAX / 2) {
            new_cap = needed;
            break;
        }
        new_cap *= 2;
    }
    char *p = realloc(b->data, new_cap);
    if (!p) {
        b->oom = true;
        return;
    }
    b->data = p;
    b->cap = new_cap;
}

void buf_append(Buf *b, const char *s, size_t n) {
    if (n == 0 || b->oom) return;
    buf_reserve(b, n);
    if (b->oom) return;
    memcpy(b->data + b->len, s, n);
    b->len += n;
    b->data[b->len] = '\0';
}

void buf_append_str(Buf *b, const char *s) {
    if (!s) return;
    buf_append(b, s, strlen(s));
}

void buf_append_char(Buf *b, char c) {
    buf_reserve(b, 1);
    if (b->oom) return;
    b->data[b->len++] = c;
    b->data[b->len] = '\0';
}

void buf_append_i64(Buf *b, int64_t v) {
    char tmp[32];
    int n = snprintf(tmp, sizeof(tmp), "%lld", (long long)v);
    if (n > 0) buf_append(b, tmp, (size_t)n);
}

void buf_append_u64(Buf *b, uint64_t v) {
    char tmp[32];
    int n = snprintf(tmp, sizeof(tmp), "%llu", (unsigned long long)v);
    if (n > 0) buf_append(b, tmp, (size_t)n);
}

void buf_append_printf(Buf *b, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    va_list ap2;
    va_copy(ap2, ap);
    int n = vsnprintf(NULL, 0, fmt, ap);
    va_end(ap);
    if (n < 0) {
        va_end(ap2);
        return;
    }
    buf_reserve(b, (size_t)n);
    if (!b->oom) {
        vsnprintf(b->data + b->len, (size_t)n + 1, fmt, ap2);
        b->len += (size_t)n;
    }
    va_end(ap2);
}

/* ── Arena ────────────────────────────────────────────────────────────────── */

#define ARENA_DEFAULT_CHUNK (64u * 1024u)

void arena_init(Arena *a) {
    a->chunks = NULL;
}

void arena_free(Arena *a) {
    ArenaChunk *c = a->chunks;
    while (c) {
        ArenaChunk *next = c->next;
        free(c);
        c = next;
    }
    a->chunks = NULL;
}

void arena_merge(Arena *dst, Arena *src) {
    if (!src->chunks) return;
    ArenaChunk *tail = src->chunks;
    while (tail->next) tail = tail->next;
    tail->next = dst->chunks;
    dst->chunks = src->chunks;
    src->chunks = NULL;
}

void *arena_alloc(Arena *a, size_t size, size_t align) {
    if (align < 1) align = 1;
    ArenaChunk *c = a->chunks;
    if (c) {
        size_t off = (c->used + align - 1) & ~(align - 1);
        if (off <= c->cap && size <= c->cap - off) {
            c->used = off + size;
            return c->data + off;
        }
    }
    size_t cap = ARENA_DEFAULT_CHUNK;
    if (size + align > cap) cap = size + align;
    ArenaChunk *nc = malloc(sizeof(ArenaChunk) + cap);
    if (!nc) return NULL;
    nc->used = 0;
    nc->cap = cap;
    nc->next = a->chunks;
    a->chunks = nc;
    size_t off = (nc->used + align - 1) & ~(align - 1);
    nc->used = off + size;
    return nc->data + off;
}

char *arena_strndup(Arena *a, const char *s, size_t n) {
    char *p = arena_alloc(a, n + 1, 1);
    if (!p) return NULL;
    if (n > 0) memcpy(p, s, n);
    p[n] = '\0';
    return p;
}

/* ── UTF-8 decoding & sanitization ────────────────────────────────────────── */

/* Decodes one UTF-8 codepoint. On invalid byte, returns 0xFFFD and *out_len = 1. */
static uint32_t decode_utf8(const unsigned char *s, size_t n, size_t *out_len) {
    unsigned char c0 = s[0];
    if (c0 < 0x80) {
        *out_len = 1;
        return c0;
    }
    if ((c0 & 0xE0) == 0xC0) {
        if (n >= 2 && (s[1] & 0xC0) == 0x80) {
            uint32_t cp = ((uint32_t)(c0 & 0x1F) << 6) | (uint32_t)(s[1] & 0x3F);
            if (cp >= 0x80) {
                *out_len = 2;
                return cp;
            }
        }
        *out_len = 1;
        return 0xFFFD;
    }
    if ((c0 & 0xF0) == 0xE0) {
        if (n >= 3 && (s[1] & 0xC0) == 0x80 && (s[2] & 0xC0) == 0x80) {
            uint32_t cp = ((uint32_t)(c0 & 0x0F) << 12) |
                          ((uint32_t)(s[1] & 0x3F) << 6) |
                          (uint32_t)(s[2] & 0x3F);
            if (cp >= 0x800 && !(cp >= 0xD800 && cp <= 0xDFFF)) {
                *out_len = 3;
                return cp;
            }
        }
        *out_len = 1;
        return 0xFFFD;
    }
    if ((c0 & 0xF8) == 0xF0) {
        if (n >= 4 && (s[1] & 0xC0) == 0x80 && (s[2] & 0xC0) == 0x80 && (s[3] & 0xC0) == 0x80) {
            uint32_t cp = ((uint32_t)(c0 & 0x07) << 18) |
                          ((uint32_t)(s[1] & 0x3F) << 12) |
                          ((uint32_t)(s[2] & 0x3F) << 6) |
                          (uint32_t)(s[3] & 0x3F);
            if (cp >= 0x10000 && cp <= 0x10FFFF) {
                *out_len = 4;
                return cp;
            }
        }
        *out_len = 1;
        return 0xFFFD;
    }
    *out_len = 1;
    return 0xFFFD;
}

static bool is_unsafe_rune(uint32_t r) {
    if (r >= 0x80 && r <= 0x9F) return true;
    if (r >= 0x202A && r <= 0x202E) return true;
    if (r >= 0x2066 && r <= 0x2069) return true;
    if (r == 0x200E || r == 0x200F || r == 0x061C) return true;
    return false;
}

void buf_append_textsafe(Buf *b, const char *s, size_t n) {
    const unsigned char *u = (const unsigned char *)s;
    size_t i = 0;
    while (i < n) {
        unsigned char c = u[i];
        if (c < 0x80) {
            if (c == '\n') {
                buf_append(b, "\\n", 2);
            } else if (c == '\r') {
                buf_append(b, "\\r", 2);
            } else if (c == '\t') {
                buf_append(b, "\\t", 2);
            } else if (c < 0x20 || c == 0x7F) {
                buf_append_char(b, '?');
            } else {
                buf_append_char(b, (char)c);
            }
            i++;
        } else {
            size_t clen = 0;
            uint32_t cp = decode_utf8(u + i, n - i, &clen);
            if (cp == 0xFFFD && clen == 1) {
                buf_append(b, "\xEF\xBF\xBD", 3);
            } else if (is_unsafe_rune(cp)) {
                buf_append_char(b, '?');
            } else {
                buf_append(b, s + i, clen);
            }
            i += clen;
        }
    }
}

static const char HEX_DIGITS[16] = "0123456789abcdef";

void buf_append_json_str(Buf *b, const char *s, size_t n) {
    buf_append_char(b, '"');
    const unsigned char *u = (const unsigned char *)s;
    size_t i = 0;
    while (i < n) {
        unsigned char c = u[i];
        if (c >= 0x20 && c < 0x7F && c != '"' && c != '\\') {
            size_t start = i;
            i++;
            while (i < n && u[i] >= 0x20 && u[i] < 0x7F && u[i] != '"' && u[i] != '\\') {
                i++;
            }
            buf_append(b, s + start, i - start);
            continue;
        }
        if (c >= 0x80) {
            size_t clen = 0;
            uint32_t cp = decode_utf8(u + i, n - i, &clen);
            if (cp == 0xFFFD && clen == 1) {
                buf_append(b, "\xEF\xBF\xBD", 3);
            } else {
                buf_append(b, s + i, clen);
            }
            i += clen;
            continue;
        }
        switch (c) {
        case '"':  buf_append(b, "\\\"", 2); break;
        case '\\': buf_append(b, "\\\\", 2); break;
        case '\n': buf_append(b, "\\n", 2); break;
        case '\r': buf_append(b, "\\r", 2); break;
        case '\t': buf_append(b, "\\t", 2); break;
        default: {
            char esc[6] = {'\\', 'u', '0', '0', HEX_DIGITS[c >> 4], HEX_DIGITS[c & 0xF]};
            buf_append(b, esc, 6);
            break;
        }
        }
        i++;
    }
    buf_append_char(b, '"');
}

void buf_append_prom_label(Buf *b, const char *s, size_t n) {
    const unsigned char *u = (const unsigned char *)s;
    size_t i = 0;
    while (i < n) {
        unsigned char c = u[i];
        if (c == '\\') {
            buf_append(b, "\\\\", 2);
            i++;
        } else if (c == '"') {
            buf_append(b, "\\\"", 2);
            i++;
        } else if (c == '\n') {
            buf_append(b, "\\n", 2);
            i++;
        } else if (c < 0x80) {
            buf_append_char(b, (char)c);
            i++;
        } else {
            size_t clen = 0;
            uint32_t cp = decode_utf8(u + i, n - i, &clen);
            if (cp == 0xFFFD && clen == 1) {
                buf_append(b, "\xEF\xBF\xBD", 3);
            } else {
                buf_append(b, s + i, clen);
            }
            i += clen;
        }
    }
}

void buf_append_size(Buf *b, int64_t size) {
    static const char *units[5] = {"B", "KiB", "MiB", "GiB", "TiB"};
    double f = (double)size;
    int idx = 0;
    while (f >= 1024.0 && idx < 4) {
        f /= 1024.0;
        idx++;
    }
    buf_append_printf(b, "%.1f %s", f, units[idx]);
}

void buf_append_node_path(Buf *b, const Node *n) {
    if (!n) return;
    if (!n->parent) {
        buf_append(b, n->name, n->name_len);
        return;
    }
    /* Collect chain */
    size_t depth = 0;
    for (const Node *p = n; p; p = p->parent) depth++;
    const Node *stack_buf[64];
    const Node **chain = stack_buf;
    if (depth > 64) {
        chain = malloc(depth * sizeof(Node *));
        if (!chain) return;
    }
    size_t idx = depth;
    for (const Node *p = n; p; p = p->parent) {
        chain[--idx] = p;
    }
    buf_append(b, chain[0]->name, chain[0]->name_len);
    bool root_is_slash = (chain[0]->name_len == 1 && chain[0]->name[0] == '/');
    for (size_t i = 1; i < depth; i++) {
        if (!(i == 1 && root_is_slash)) {
            buf_append_char(b, '/');
        }
        buf_append(b, chain[i]->name, chain[i]->name_len);
    }
    if (chain != stack_buf) free(chain);
}

int compare_node_paths(const Node *a, const Node *b) {
    if (a == b) return 0;
    const Node *sa[64], *sb[64];
    size_t da = 0, db = 0;
    for (const Node *p = a; p; p = p->parent) da++;
    for (const Node *p = b; p; p = p->parent) db++;
    const Node **ca = da <= 64 ? sa : malloc(da * sizeof(Node *));
    const Node **cb = db <= 64 ? sb : malloc(db * sizeof(Node *));
    if (!ca || !cb) {
        if (ca && ca != sa) free(ca);
        if (cb && cb != sb) free(cb);
        return 0;
    }
    size_t i = da;
    for (const Node *p = a; p; p = p->parent) ca[--i] = p;
    i = db;
    for (const Node *p = b; p; p = p->parent) cb[--i] = p;

    size_t min_d = da < db ? da : db;
    int cmp = 0;
    for (size_t k = 0; k < min_d; k++) {
        if (ca[k] == cb[k]) continue;
        size_t la = ca[k]->name_len;
        size_t lb = cb[k]->name_len;
        size_t lm = la < lb ? la : lb;
        int r = memcmp(ca[k]->name, cb[k]->name, lm);
        if (r != 0) { cmp = r; break; }
        if (la != lb) { cmp = (la < lb) ? -1 : 1; break; }
    }
    if (cmp == 0 && da != db) {
        cmp = (da < db) ? -1 : 1;
    }
    if (ca != sa) free(ca);
    if (cb != sb) free(cb);
    return cmp;
}

const char *describe_errno(int errnum) {
    switch (errnum) {
    case EACCES:
    case EPERM:  return "permission refusée";
    case ENOENT: return "introuvable";
    case EIO:    return "erreur d'entrée/sortie";
    case ELOOP:  return "trop de liens symboliques";
    case ENOTDIR: return "pas un dossier";
    case ESTALE: return "handle NFS périmé";
    default:     return strerror(errnum);
    }
}

/* Cleans a path lexicographically like Go's filepath.Abs (without resolving symlinks) */
char *resolve_abs_path(const char *path) {
    if (!path || !path[0]) path = ".";
    Buf raw;
    buf_init(&raw, 256);
    if (path[0] == '/') {
        buf_append_str(&raw, path);
    } else {
        char cwd[PATH_MAX];
        if (getcwd(cwd, sizeof(cwd))) {
            buf_append_str(&raw, cwd);
            if (raw.len > 0 && raw.data[raw.len - 1] != '/') {
                buf_append_char(&raw, '/');
            }
            buf_append_str(&raw, path);
        } else {
            buf_append_str(&raw, path);
        }
    }

    /* Split on '/' and resolve '.' and '..' */
    char **parts = NULL;
    size_t parts_len = 0, parts_cap = 0;
    char *p = raw.data;
    while (p && *p) {
        while (*p == '/') p++;
        if (!*p) break;
        char *start = p;
        while (*p && *p != '/') p++;
        size_t len = (size_t)(p - start);
        if (len == 1 && start[0] == '.') {
            continue;
        }
        if (len == 2 && start[0] == '.' && start[1] == '.') {
            if (parts_len > 0) parts_len--;
            continue;
        }
        if (parts_len == parts_cap) {
            parts_cap = parts_cap ? parts_cap * 2 : 16;
            char **np = realloc(parts, parts_cap * sizeof(char *));
            if (!np) {
                free(parts);
                buf_free(&raw);
                return strdup(path);
            }
            parts = np;
        }
        /* Store start and NUL-terminate in-place if needed */
        if (*p == '/') {
            *p = '\0';
            p++;
        }
        parts[parts_len++] = start;
    }

    Buf out;
    buf_init(&out, raw.len + 2);
    if (parts_len == 0) {
        buf_append_char(&out, '/');
    } else {
        for (size_t i = 0; i < parts_len; i++) {
            buf_append_char(&out, '/');
            buf_append_str(&out, parts[i]);
        }
    }
    free(parts);
    buf_free(&raw);
    return out.data ? out.data : strdup("/");
}

DiskInfo get_disk_info(const char *path) {
    DiskInfo d = {0, 0, 0};
    struct statvfs st;
    if (statvfs(path, &st) != 0) return d;
    uint64_t bsize = st.f_frsize ? (uint64_t)st.f_frsize : (uint64_t)st.f_bsize;
    d.total = (int64_t)((uint64_t)st.f_blocks * bsize);
    d.avail = (int64_t)((uint64_t)st.f_bavail * bsize);
    uint64_t free_all = (uint64_t)st.f_bfree * bsize;
    if ((uint64_t)d.total >= free_all) {
        d.used = (int64_t)((uint64_t)d.total - free_all);
    }
    return d;
}

int write_atomic_file(const char *path, WriteCallback cb, void *ctx, bool exclusive, char *errbuf, size_t errbuf_sz) {
    const char *slash = strrchr(path, '/');
    Buf tmp_tmpl;
    buf_init(&tmp_tmpl, strlen(path) + 32);
    if (slash) {
        buf_append(&tmp_tmpl, path, (size_t)(slash - path + 1));
        buf_append_char(&tmp_tmpl, '.');
        buf_append_str(&tmp_tmpl, slash + 1);
    } else {
        buf_append_str(&tmp_tmpl, ".");
        buf_append_str(&tmp_tmpl, path);
    }
    buf_append_str(&tmp_tmpl, ".XXXXXX");

    int fd = mkstemp(tmp_tmpl.data);
    if (fd < 0) {
        if (errbuf) snprintf(errbuf, errbuf_sz, "%s : %s", path, strerror(errno));
        buf_free(&tmp_tmpl);
        return -1;
    }
    FILE *f = fdopen(fd, "wb");
    if (!f) {
        int e = errno;
        close(fd);
        unlink(tmp_tmpl.data);
        if (errbuf) snprintf(errbuf, errbuf_sz, "%s : %s", path, strerror(e));
        buf_free(&tmp_tmpl);
        return -1;
    }
    int rc = cb(f, ctx);
    if (rc != 0 || fflush(f) != 0 || ferror(f)) {
        int e = errno ? errno : EIO;
        fclose(f);
        unlink(tmp_tmpl.data);
        if (errbuf && !errbuf[0]) snprintf(errbuf, errbuf_sz, "%s : %s", path, strerror(e));
        buf_free(&tmp_tmpl);
        return -1;
    }
    (void)fchmod(fileno(f), 0644);
    if (fclose(f) != 0) {
        int e = errno;
        unlink(tmp_tmpl.data);
        if (errbuf) snprintf(errbuf, errbuf_sz, "%s : %s", path, strerror(e));
        buf_free(&tmp_tmpl);
        return -1;
    }
    if (exclusive) {
        if (link(tmp_tmpl.data, path) != 0) {
            int e = errno;
            unlink(tmp_tmpl.data);
            if (errbuf) snprintf(errbuf, errbuf_sz, "%s : %s", path, strerror(e));
            buf_free(&tmp_tmpl);
            return e == EEXIST ? -2 : -1;
        }
        unlink(tmp_tmpl.data);
    } else {
        if (rename(tmp_tmpl.data, path) != 0) {
            int e = errno;
            unlink(tmp_tmpl.data);
            if (errbuf) snprintf(errbuf, errbuf_sz, "%s : %s", path, strerror(e));
            buf_free(&tmp_tmpl);
            return -1;
        }
    }
    buf_free(&tmp_tmpl);
    return 0;
}
