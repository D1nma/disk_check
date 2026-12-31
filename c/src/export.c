#define _GNU_SOURCE
#include "common.h"

#include <ctype.h>
#include <errno.h>
#include <stdalign.h>
#include <stdlib.h>
#include <string.h>

/* ── ncdu Write ───────────────────────────────────────────────────────────── */

static void ncdu_append_info(Buf *b, const Node *n, bool is_root, uint64_t *last_dev) {
    buf_append_str(b, "{\"name\":");
    buf_append_json_str(b, n->name, n->name_len);
    int64_t own = n->is_dir ? n->own_size : n->size;
    if (own > 0) {
        buf_append_printf(b, ",\"asize\":%lld,\"dsize\":%lld", (long long)own, (long long)own);
    }
    if (n->is_dir && !is_root && (n->flags & FLAG_MOUNT_ROOT)) {
        (*last_dev)++;
        buf_append_printf(b, ",\"dev\":%llu", (unsigned long long)(*last_dev));
    }
    if (n->mod_time > 0) {
        buf_append_printf(b, ",\"mtime\":%lld", (long long)n->mod_time);
    }
    if (n->flags & FLAG_UNREADABLE) {
        buf_append_str(b, ",\"read_error\":true");
    }
    buf_append_char(b, '}');
}

typedef struct {
    const Node *n;
    size_t idx;
} NcduFrame;

int write_ncdu(FILE *out, const Node *root, const NcduMeta *meta) {
    if (!root) return -1;
    const char *progname = (meta && meta->progname && meta->progname[0]) ? meta->progname : "disk-explorer";
    int64_t ts = (meta && meta->timestamp != 0) ? meta->timestamp : (int64_t)time(NULL);

    Buf b;
    buf_init(&b, 4096);
    buf_append_str(&b, "[1,2,{\"progname\":");
    buf_append_json_str(&b, progname, strlen(progname));
    if (meta && meta->progver && meta->progver[0]) {
        buf_append_str(&b, ",\"progver\":");
        buf_append_json_str(&b, meta->progver, strlen(meta->progver));
    }
    buf_append_printf(&b, ",\"timestamp\":%lld", (long long)ts);
    if (meta && meta->host && meta->host[0]) {
        buf_append_str(&b, ",\"de_host\":");
        buf_append_json_str(&b, meta->host, strlen(meta->host));
    }
    if (meta && meta->fs_total > 0) {
        buf_append_printf(&b, ",\"de_fs_total\":%lld,\"de_fs_used\":%lld,\"de_fs_avail\":%lld",
                          (long long)meta->fs_total, (long long)meta->fs_used, (long long)meta->fs_avail);
    }
    buf_append_str(&b, "},\n");
    if (root->is_dir) buf_append_char(&b, '[');
    uint64_t last_dev = 0;
    ncdu_append_info(&b, root, true, &last_dev);
    if (fwrite(b.data, 1, b.len, out) != b.len) {
        buf_free(&b);
        return -1;
    }

    if (root->is_dir) {
        size_t cap = 64, len = 1;
        NcduFrame *stack = malloc(cap * sizeof(NcduFrame));
        if (!stack) { buf_free(&b); return -1; }
        stack[0] = (NcduFrame){ .n = root, .idx = 0 };
        while (len > 0) {
            NcduFrame *f = &stack[len - 1];
            if (f->idx == f->n->children_len) {
                if (fputc(']', out) == EOF) { free(stack); buf_free(&b); return -1; }
                len--;
                continue;
            }
            const Node *c = f->n->children[f->idx++];
            if (!c) continue;
            buf_clear(&b);
            buf_append_str(&b, ",\n");
            if (c->is_dir) buf_append_char(&b, '[');
            ncdu_append_info(&b, c, false, &last_dev);
            if (fwrite(b.data, 1, b.len, out) != b.len) {
                free(stack); buf_free(&b); return -1;
            }
            if (c->is_dir) {
                if (len == cap) {
                    cap *= 2;
                    NcduFrame *ns = realloc(stack, cap * sizeof(NcduFrame));
                    if (!ns) { free(stack); buf_free(&b); return -1; }
                    stack = ns;
                }
                stack[len++] = (NcduFrame){ .n = c, .idx = 0 };
            }
        }
        free(stack);
    }

    int rc = (fwrite("]\n", 1, 2, out) == 2 && !b.oom) ? 0 : -1;
    buf_free(&b);
    return rc;
}

/* ── ncdu Read (recursive-descent JSON parser with strict EOF/truncation checks) ── */

typedef struct {
    const char *src;
    size_t len;
    size_t pos;
    Arena *arena;
    char *errbuf;
    size_t errbuf_sz;
    bool has_err;
    int depth;
} JsonParser;

static void jp_err(JsonParser *p, const char *msg) {
    if (!p->has_err) {
        p->has_err = true;
        if (p->errbuf && p->errbuf_sz > 0) {
            snprintf(p->errbuf, p->errbuf_sz, "import ncdu : %s", msg);
        }
    }
}

static void jp_skip_ws(JsonParser *p) {
    while (p->pos < p->len) {
        char c = p->src[p->pos];
        if (c == ' ' || c == '\t' || c == '\r' || c == '\n') p->pos++;
        else break;
    }
}

static bool jp_expect(JsonParser *p, char expected) {
    jp_skip_ws(p);
    if (p->pos >= p->len || p->src[p->pos] != expected) {
        jp_err(p, "JSON tronqué ou invalide");
        return false;
    }
    p->pos++;
    return true;
}

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static void append_utf8_cp(Buf *b, uint32_t cp) {
    if (cp < 0x80) {
        buf_append_char(b, (char)cp);
    } else if (cp < 0x800) {
        buf_append_char(b, (char)(0xC0 | (cp >> 6)));
        buf_append_char(b, (char)(0x80 | (cp & 0x3F)));
    } else if (cp < 0x10000) {
        buf_append_char(b, (char)(0xE0 | (cp >> 12)));
        buf_append_char(b, (char)(0x80 | ((cp >> 6) & 0x3F)));
        buf_append_char(b, (char)(0x80 | (cp & 0x3F)));
    } else if (cp <= 0x10FFFF) {
        buf_append_char(b, (char)(0xF0 | (cp >> 18)));
        buf_append_char(b, (char)(0x80 | ((cp >> 12) & 0x3F)));
        buf_append_char(b, (char)(0x80 | ((cp >> 6) & 0x3F)));
        buf_append_char(b, (char)(0x80 | (cp & 0x3F)));
    } else {
        buf_append(b, "\xEF\xBF\xBD", 3);
    }
}

static bool jp_parse_string(JsonParser *p, Buf *out) {
    buf_clear(out);
    if (!jp_expect(p, '"')) return false;
    while (p->pos < p->len) {
        unsigned char c = (unsigned char)p->src[p->pos++];
        if (c == '"') return true;
        if (c < 0x20) {
            jp_err(p, "caractère de contrôle dans une chaîne JSON");
            return false;
        }
        if (c != '\\') {
            buf_append_char(out, (char)c);
            continue;
        }
        if (p->pos >= p->len) {
            jp_err(p, "chaîne JSON tronquée");
            return false;
        }
        char esc = p->src[p->pos++];
        switch (esc) {
        case '"':  buf_append_char(out, '"'); break;
        case '\\': buf_append_char(out, '\\'); break;
        case '/':  buf_append_char(out, '/'); break;
        case 'b':  buf_append_char(out, '\b'); break;
        case 'f':  buf_append_char(out, '\f'); break;
        case 'n':  buf_append_char(out, '\n'); break;
        case 'r':  buf_append_char(out, '\r'); break;
        case 't':  buf_append_char(out, '\t'); break;
        case 'u': {
            if (p->pos + 4 > p->len) { jp_err(p, "\\u tronqué"); return false; }
            uint32_t cp = 0;
            for (int i = 0; i < 4; i++) {
                int hv = hex_val(p->src[p->pos++]);
                if (hv < 0) { jp_err(p, "\\u invalide"); return false; }
                cp = (cp << 4) | (uint32_t)hv;
            }
            if (cp >= 0xD800 && cp <= 0xDBFF && p->pos + 6 <= p->len &&
                p->src[p->pos] == '\\' && p->src[p->pos + 1] == 'u') {
                uint32_t low = 0;
                bool ok = true;
                for (int i = 0; i < 4; i++) {
                    int hv = hex_val(p->src[p->pos + 2 + i]);
                    if (hv < 0) { ok = false; break; }
                    low = (low << 4) | (uint32_t)hv;
                }
                if (ok && low >= 0xDC00 && low <= 0xDFFF) {
                    p->pos += 6;
                    cp = 0x10000 + (((cp - 0xD800) << 10) | (low - 0xDC00));
                }
            }
            append_utf8_cp(out, cp);
            break;
        }
        default:
            jp_err(p, "échappement JSON inconnu");
            return false;
        }
    }
    jp_err(p, "chaîne JSON non fermée");
    return false;
}

static bool jp_parse_i64(JsonParser *p, int64_t *out) {
    jp_skip_ws(p);
    if (p->pos >= p->len) { jp_err(p, "nombre attendu"); return false; }
    size_t start = p->pos;
    if (p->src[p->pos] == '-') p->pos++;
    if (p->pos >= p->len || !isdigit((unsigned char)p->src[p->pos])) {
        jp_err(p, "nombre JSON invalide");
        return false;
    }
    while (p->pos < p->len && isdigit((unsigned char)p->src[p->pos])) p->pos++;
    if (p->pos < p->len && (p->src[p->pos] == '.' || p->src[p->pos] == 'e' || p->src[p->pos] == 'E')) {
        while (p->pos < p->len && (isdigit((unsigned char)p->src[p->pos]) ||
               p->src[p->pos] == '.' || p->src[p->pos] == 'e' || p->src[p->pos] == 'E' ||
               p->src[p->pos] == '+' || p->src[p->pos] == '-')) {
            p->pos++;
        }
    }
    char tmp[64];
    size_t n = p->pos - start;
    if (n >= sizeof(tmp)) n = sizeof(tmp) - 1;
    memcpy(tmp, p->src + start, n);
    tmp[n] = '\0';
    *out = strtoll(tmp, NULL, 10);
    return true;
}

static bool jp_parse_bool(JsonParser *p, bool *out) {
    jp_skip_ws(p);
    if (p->pos + 4 <= p->len && memcmp(p->src + p->pos, "true", 4) == 0) {
        p->pos += 4; *out = true; return true;
    }
    if (p->pos + 5 <= p->len && memcmp(p->src + p->pos, "false", 5) == 0) {
        p->pos += 5; *out = false; return true;
    }
    jp_err(p, "booléen attendu");
    return false;
}

static bool jp_skip_value(JsonParser *p);

static bool jp_skip_value(JsonParser *p) {
    jp_skip_ws(p);
    if (p->pos >= p->len) { jp_err(p, "valeur JSON manquante"); return false; }
    if (++p->depth > 512) { jp_err(p, "profondeur JSON excessive"); return false; }
    char c = p->src[p->pos];
    bool ok = false;
    if (c == '"') {
        Buf tmp; buf_init(&tmp, 32);
        ok = jp_parse_string(p, &tmp);
        buf_free(&tmp);
    } else if (c == '{') {
        p->pos++;
        jp_skip_ws(p);
        if (p->pos < p->len && p->src[p->pos] == '}') { p->pos++; ok = true; }
        else {
            Buf key; buf_init(&key, 32);
            ok = true;
            for (;;) {
                if (!jp_parse_string(p, &key) || !jp_expect(p, ':') || !jp_skip_value(p)) { ok = false; break; }
                jp_skip_ws(p);
                if (p->pos < p->len && p->src[p->pos] == ',') { p->pos++; continue; }
                if (p->pos < p->len && p->src[p->pos] == '}') { p->pos++; break; }
                jp_err(p, "objet JSON tronqué"); ok = false; break;
            }
            buf_free(&key);
        }
    } else if (c == '[') {
        p->pos++;
        jp_skip_ws(p);
        if (p->pos < p->len && p->src[p->pos] == ']') { p->pos++; ok = true; }
        else {
            ok = true;
            for (;;) {
                if (!jp_skip_value(p)) { ok = false; break; }
                jp_skip_ws(p);
                if (p->pos < p->len && p->src[p->pos] == ',') { p->pos++; continue; }
                if (p->pos < p->len && p->src[p->pos] == ']') { p->pos++; break; }
                jp_err(p, "tableau JSON tronqué"); ok = false; break;
            }
        }
    } else if (c == 't' && p->pos + 4 <= p->len && memcmp(p->src + p->pos, "true", 4) == 0) {
        p->pos += 4; ok = true;
    } else if (c == 'f' && p->pos + 5 <= p->len && memcmp(p->src + p->pos, "false", 5) == 0) {
        p->pos += 5; ok = true;
    } else if (c == 'n' && p->pos + 4 <= p->len && memcmp(p->src + p->pos, "null", 4) == 0) {
        p->pos += 4; ok = true;
    } else {
        int64_t dummy;
        ok = jp_parse_i64(p, &dummy);
    }
    p->depth--;
    return ok;
}

static bool jp_parse_info_obj(JsonParser *p, Node *node) {
    if (!jp_expect(p, '{')) return false;
    jp_skip_ws(p);
    if (p->pos < p->len && p->src[p->pos] == '}') {
        p->pos++;
        return true;
    }
    Buf key, val;
    buf_init(&key, 32);
    buf_init(&val, 128);
    int64_t asize = 0, dsize = 0;
    bool has_dsize = false, has_asize = false, has_name = false;

    for (;;) {
        if (!jp_parse_string(p, &key) || !jp_expect(p, ':')) {
            buf_free(&key); buf_free(&val); return false;
        }
        if (key.len == 4 && memcmp(key.data, "name", 4) == 0) {
            if (!jp_parse_string(p, &val)) { buf_free(&key); buf_free(&val); return false; }
            node->name = arena_strndup(p->arena, val.data ? val.data : "", val.len);
            node->name_len = (uint32_t)val.len;
            has_name = true;
        } else if (key.len == 5 && memcmp(key.data, "dsize", 5) == 0) {
            if (!jp_parse_i64(p, &dsize)) { buf_free(&key); buf_free(&val); return false; }
            has_dsize = true;
        } else if (key.len == 5 && memcmp(key.data, "asize", 5) == 0) {
            if (!jp_parse_i64(p, &asize)) { buf_free(&key); buf_free(&val); return false; }
            has_asize = true;
        } else if (key.len == 5 && memcmp(key.data, "mtime", 5) == 0) {
            if (!jp_parse_i64(p, &node->mod_time)) { buf_free(&key); buf_free(&val); return false; }
        } else if (key.len == 10 && memcmp(key.data, "read_error", 10) == 0) {
            bool re = false;
            if (!jp_parse_bool(p, &re)) { buf_free(&key); buf_free(&val); return false; }
            if (re) node->flags |= FLAG_UNREADABLE;
        } else if (key.len == 3 && memcmp(key.data, "dev", 3) == 0) {
            int64_t dev = 0;
            if (!jp_parse_i64(p, &dev)) { buf_free(&key); buf_free(&val); return false; }
            if (dev > 0) node->flags |= FLAG_MOUNT_ROOT;
        } else {
            if (!jp_skip_value(p)) { buf_free(&key); buf_free(&val); return false; }
        }
        jp_skip_ws(p);
        if (p->pos < p->len && p->src[p->pos] == ',') { p->pos++; continue; }
        if (p->pos < p->len && p->src[p->pos] == '}') { p->pos++; break; }
        jp_err(p, "objet d'entrée tronqué");
        buf_free(&key); buf_free(&val); return false;
    }
    buf_free(&key);
    buf_free(&val);
    if (!has_name) {
        jp_err(p, "entrée sans nom");
        return false;
    }
    int64_t sz = has_dsize ? dsize : (has_asize ? asize : 0);
    if (sz < 0) sz = 0;
    node->size = sz;
    node->own_size = sz;
    return true;
}

static Node *jp_parse_entry(JsonParser *p, Node *parent) {
    jp_skip_ws(p);
    if (p->pos >= p->len) { jp_err(p, "entrée tronquée"); return NULL; }
    if (++p->depth > 512) { jp_err(p, "profondeur excessive"); return NULL; }

    Node *n = arena_alloc(p->arena, sizeof(Node), alignof(Node));
    if (!n) { jp_err(p, "mémoire insuffisante"); p->depth--; return NULL; }
    memset(n, 0, sizeof(*n));
    n->parent = parent;

    if (p->src[p->pos] == '{') {
        n->is_dir = false;
        if (!jp_parse_info_obj(p, n)) { p->depth--; return NULL; }
        n->file_count = 1;
        p->depth--;
        return n;
    }
    if (p->src[p->pos] == '[') {
        p->pos++;
        n->is_dir = true;
        if (!jp_parse_info_obj(p, n)) { p->depth--; return NULL; }
        int64_t own = n->own_size;
        int64_t files = 0, dirs = 0, total = own;

        Node **kids = NULL;
        size_t klen = 0, kcap = 0;
        for (;;) {
            jp_skip_ws(p);
            if (p->pos < p->len && p->src[p->pos] == ']') { p->pos++; break; }
            if (p->pos >= p->len || p->src[p->pos] != ',') {
                jp_err(p, "tableau de dossier tronqué");
                free(kids); p->depth--; return NULL;
            }
            p->pos++;
            Node *c = jp_parse_entry(p, n);
            if (!c) { free(kids); p->depth--; return NULL; }
            if (klen == kcap) {
                size_t ncap = kcap ? kcap * 2 : 8;
                Node **nk = realloc(kids, ncap * sizeof(Node *));
                if (!nk) { free(kids); jp_err(p, "mémoire insuffisante"); p->depth--; return NULL; }
                kids = nk; kcap = ncap;
            }
            kids[klen++] = c;
            total += c->size;
            if (c->is_dir) {
                files += c->file_count;
                dirs += 1 + c->dir_count;
                if (node_incomplete(c)) n->flags |= FLAG_PARTIAL;
            } else {
                files++;
            }
        }
        if (klen > 0) {
            Node **ak = arena_alloc(p->arena, klen * sizeof(Node *), alignof(Node *));
            if (!ak) { free(kids); jp_err(p, "mémoire insuffisante"); p->depth--; return NULL; }
            memcpy(ak, kids, klen * sizeof(Node *));
            n->children = ak;
            n->children_len = (uint32_t)klen;
        }
        free(kids);
        n->size = total;
        n->own_size = own;
        n->file_count = (int32_t)files;
        n->dir_count = (int32_t)dirs;
        p->depth--;
        return n;
    }

    jp_err(p, "entrée JSON invalide");
    p->depth--;
    return NULL;
}

void ncdu_meta_free(NcduMeta *m) {
    if (!m) return;
    free(m->progname);
    free(m->progver);
    free(m->host);
    memset(m, 0, sizeof(*m));
}

int read_ncdu(FILE *in, ScanResult *out_res, NcduMeta *out_meta, char *errbuf, size_t errbuf_sz) {
    memset(out_res, 0, sizeof(*out_res));
    memset(out_meta, 0, sizeof(*out_meta));
    arena_init(&out_res->arena);

    /* Read all input */
    Buf raw;
    buf_init(&raw, 65536);
    char chunk[16384];
    for (;;) {
        size_t n = fread(chunk, 1, sizeof(chunk), in);
        if (n > 0) buf_append(&raw, chunk, n);
        if (n < sizeof(chunk)) {
            if (ferror(in)) {
                if (errbuf) snprintf(errbuf, errbuf_sz, "import ncdu : erreur de lecture");
                buf_free(&raw);
                return -1;
            }
            break;
        }
    }
    if (raw.oom || raw.len == 0) {
        if (errbuf) snprintf(errbuf, errbuf_sz, "import ncdu : fichier vide");
        buf_free(&raw);
        return -1;
    }

    JsonParser p = {
        .src = raw.data,
        .len = raw.len,
        .pos = 0,
        .arena = &out_res->arena,
        .errbuf = errbuf,
        .errbuf_sz = errbuf_sz,
        .has_err = false,
        .depth = 0,
    };

    int64_t major = 0, minor = 0;
    if (!jp_expect(&p, '[') || !jp_parse_i64(&p, &major) || !jp_expect(&p, ',') ||
        !jp_parse_i64(&p, &minor) || !jp_expect(&p, ',') || !jp_expect(&p, '{')) {
        buf_free(&raw);
        scan_result_free(out_res);
        ncdu_meta_free(out_meta);
        return -1;
    }
    if (major != 1) {
        if (errbuf) snprintf(errbuf, errbuf_sz, "import ncdu : version non supportée (%lld.%lld)",
                             (long long)major, (long long)minor);
        buf_free(&raw);
        scan_result_free(out_res);
        ncdu_meta_free(out_meta);
        return -1;
    }

    /* Parse metadata object */
    jp_skip_ws(&p);
    if (p.pos < p.len && p.src[p.pos] == '}') {
        p.pos++;
    } else {
        Buf key, val;
        buf_init(&key, 32);
        buf_init(&val, 128);
        for (;;) {
            if (!jp_parse_string(&p, &key) || !jp_expect(&p, ':')) {
                buf_free(&key); buf_free(&val); buf_free(&raw);
                scan_result_free(out_res); ncdu_meta_free(out_meta);
                return -1;
            }
            if (key.len == 8 && memcmp(key.data, "progname", 8) == 0) {
                if (!jp_parse_string(&p, &val)) goto meta_fail;
                free(out_meta->progname);
                out_meta->progname = strdup(val.data ? val.data : "");
            } else if (key.len == 7 && memcmp(key.data, "progver", 7) == 0) {
                if (!jp_parse_string(&p, &val)) goto meta_fail;
                free(out_meta->progver);
                out_meta->progver = strdup(val.data ? val.data : "");
            } else if (key.len == 9 && memcmp(key.data, "timestamp", 9) == 0) {
                if (!jp_parse_i64(&p, &out_meta->timestamp)) goto meta_fail;
            } else if (key.len == 7 && memcmp(key.data, "de_host", 7) == 0) {
                if (!jp_parse_string(&p, &val)) goto meta_fail;
                free(out_meta->host);
                out_meta->host = strdup(val.data ? val.data : "");
            } else if (key.len == 11 && memcmp(key.data, "de_fs_total", 11) == 0) {
                if (!jp_parse_i64(&p, &out_meta->fs_total)) goto meta_fail;
            } else if (key.len == 10 && memcmp(key.data, "de_fs_used", 10) == 0) {
                if (!jp_parse_i64(&p, &out_meta->fs_used)) goto meta_fail;
            } else if (key.len == 11 && memcmp(key.data, "de_fs_avail", 11) == 0) {
                if (!jp_parse_i64(&p, &out_meta->fs_avail)) goto meta_fail;
            } else {
                if (!jp_skip_value(&p)) goto meta_fail;
            }
            jp_skip_ws(&p);
            if (p.pos < p.len && p.src[p.pos] == ',') { p.pos++; continue; }
            if (p.pos < p.len && p.src[p.pos] == '}') { p.pos++; break; }
            jp_err(&p, "métadonnées tronquées");
        meta_fail:
            buf_free(&key); buf_free(&val); buf_free(&raw);
            scan_result_free(out_res); ncdu_meta_free(out_meta);
            return -1;
        }
        buf_free(&key);
        buf_free(&val);
    }

    if (!jp_expect(&p, ',')) {
        buf_free(&raw); scan_result_free(out_res); ncdu_meta_free(out_meta);
        return -1;
    }

    Node *root = jp_parse_entry(&p, NULL);
    if (!root || !jp_expect(&p, ']')) {
        buf_free(&raw); scan_result_free(out_res); ncdu_meta_free(out_meta);
        return -1;
    }
    jp_skip_ws(&p);
    if (p.pos != p.len) {
        jp_err(&p, "données superflues après le tableau JSON");
        buf_free(&raw); scan_result_free(out_res); ncdu_meta_free(out_meta);
        return -1;
    }

    buf_free(&raw);
    out_res->root = root;
    int64_t since = (out_meta->timestamp > 0 ? out_meta->timestamp : (int64_t)time(NULL)) - RECENT_WINDOW_SEC;
    analyze_imported_tree(out_res, since, 32);
    return 0;
}

/* ── Prometheus Write ─────────────────────────────────────────────────────── */

typedef struct {
    const Node *n;
    char *labels;
} PromDir;

static int cmp_node_name_asc(const void *a, const void *b) {
    const Node *na = *(const Node *const *)a;
    const Node *nb = *(const Node *const *)b;
    size_t ml = na->name_len < nb->name_len ? na->name_len : nb->name_len;
    int r = memcmp(na->name, nb->name, ml);
    if (r != 0) return r;
    if (na->name_len != nb->name_len) return na->name_len < nb->name_len ? -1 : 1;
    return 0;
}

typedef struct {
    PromDir *items;
    size_t len;
    size_t cap;
    const char *const_labels;
    int max_depth;
    int64_t min_bytes;
} PromCollector;

static void prom_walk(PromCollector *pc, const Node *n, int depth, Buf *pbuf, Buf *lbuf) {
    if (depth > 0 && n->size < pc->min_bytes) return;
    buf_clear(pbuf);
    buf_append_node_path(pbuf, n);
    buf_clear(lbuf);
    buf_append_char(lbuf, '{');
    if (pc->const_labels && pc->const_labels[0]) {
        buf_append_str(lbuf, pc->const_labels);
        buf_append_char(lbuf, ',');
    }
    buf_append_str(lbuf, "path=\"");
    buf_append_prom_label(lbuf, pbuf->data, pbuf->len);
    buf_append_str(lbuf, "\"}");

    /* Deduplicate identical rendered label sets */
    bool dup = false;
    for (size_t i = 0; i < pc->len; i++) {
        if (strcmp(pc->items[i].labels, lbuf->data) == 0) {
            dup = true;
            break;
        }
    }
    if (!dup) {
        if (pc->len == pc->cap) {
            size_t ncap = pc->cap ? pc->cap * 2 : 32;
            PromDir *ni = realloc(pc->items, ncap * sizeof(PromDir));
            if (ni) { pc->items = ni; pc->cap = ncap; }
        }
        if (pc->len < pc->cap) {
            pc->items[pc->len++] = (PromDir){ .n = n, .labels = strdup(lbuf->data) };
        }
    }

    if (depth >= pc->max_depth || n->children_len == 0) return;

    Node **subdirs = malloc(n->children_len * sizeof(Node *));
    if (!subdirs) return;
    size_t ns = 0;
    for (size_t i = 0; i < n->children_len; i++) {
        if (n->children[i]->is_dir) subdirs[ns++] = n->children[i];
    }
    if (ns > 1) qsort(subdirs, ns, sizeof(Node *), cmp_node_name_asc);
    for (size_t i = 0; i < ns; i++) {
        prom_walk(pc, subdirs[i], depth + 1, pbuf, lbuf);
    }
    free(subdirs);
}

int write_prom(FILE *out, const Node *root, int max_depth, int64_t min_bytes, const char *host, int64_t timestamp) {
    if (!root) return -1;
    if (max_depth <= 0) max_depth = 2;
    if (min_bytes < 0) min_bytes = 0;
    else if (min_bytes == 0) min_bytes = 100LL << 20;
    if (timestamp == 0) timestamp = (int64_t)time(NULL);

    Buf cl;
    buf_init(&cl, 64);
    if (host && host[0]) {
        buf_append_str(&cl, "host=\"");
        buf_append_prom_label(&cl, host, strlen(host));
        buf_append_char(&cl, '"');
    }

    PromCollector pc = {
        .items = NULL, .len = 0, .cap = 0,
        .const_labels = cl.data ? cl.data : "",
        .max_depth = max_depth,
        .min_bytes = min_bytes,
    };
    Buf pbuf, lbuf;
    buf_init(&pbuf, 256);
    buf_init(&lbuf, 256);
    prom_walk(&pc, root, 0, &pbuf, &lbuf);
    buf_free(&pbuf);
    buf_free(&lbuf);

    fprintf(out, "# HELP disk_explorer_directory_bytes Disk usage of a directory, du-style (bytes).\n");
    fprintf(out, "# TYPE disk_explorer_directory_bytes gauge\n");
    for (size_t i = 0; i < pc.len; i++) {
        fprintf(out, "disk_explorer_directory_bytes%s %lld\n", pc.items[i].labels, (long long)pc.items[i].n->size);
    }

    fprintf(out, "# HELP disk_explorer_directory_files Number of files below a directory.\n");
    fprintf(out, "# TYPE disk_explorer_directory_files gauge\n");
    for (size_t i = 0; i < pc.len; i++) {
        fprintf(out, "disk_explorer_directory_files%s %d\n", pc.items[i].labels, pc.items[i].n->file_count);
    }

    fprintf(out, "# HELP disk_explorer_directory_incomplete 1 if part of the directory could not be read.\n");
    fprintf(out, "# TYPE disk_explorer_directory_incomplete gauge\n");
    for (size_t i = 0; i < pc.len; i++) {
        fprintf(out, "disk_explorer_directory_incomplete%s %d\n", pc.items[i].labels, node_incomplete(pc.items[i].n) ? 1 : 0);
    }

    fprintf(out, "# HELP disk_explorer_scan_timestamp_seconds Unix time when the scan finished.\n");
    fprintf(out, "# TYPE disk_explorer_scan_timestamp_seconds gauge\n");
    if (cl.len > 0) {
        fprintf(out, "disk_explorer_scan_timestamp_seconds{%s} %lld\n", cl.data, (long long)timestamp);
    } else {
        fprintf(out, "disk_explorer_scan_timestamp_seconds %lld\n", (long long)timestamp);
    }

    for (size_t i = 0; i < pc.len; i++) free(pc.items[i].labels);
    free(pc.items);
    buf_free(&cl);
    return ferror(out) ? -1 : 0;
}
