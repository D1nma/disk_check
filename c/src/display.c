#define _GNU_SOURCE
#include "common.h"

#include <stdlib.h>
#include <string.h>

/* ── Helpers ──────────────────────────────────────────────────────────────── */

static const char *incomplete_mark(const Node *n) {
    if (n->flags & FLAG_UNREADABLE) return "  ⚠ illisible";
    if (n->flags & FLAG_PARTIAL)    return "  ⚠ incomplet";
    return "";
}

static int cmp_node_size_desc(const void *a, const void *b) {
    const Node *na = *(const Node *const *)a;
    const Node *nb = *(const Node *const *)b;
    if (na->size != nb->size) return na->size > nb->size ? -1 : 1;
    return 0;
}

static int64_t tree_display_size(const Node *n) {
    if (!n->is_dir) return n->size;
    return n->size - n->own_size;
}

static int cmp_tree_child_desc(const void *a, const void *b) {
    const Node *na = *(const Node *const *)a;
    const Node *nb = *(const Node *const *)b;
    int64_t sa = tree_display_size(na);
    int64_t sb = tree_display_size(nb);
    if (sa != sb) return sa > sb ? -1 : 1;
    return 0;
}

static void append_rel_path(Buf *b, const Node *root, const Node *n) {
    Buf full, base;
    buf_init(&full, 256);
    buf_init(&base, 256);
    buf_append_node_path(&full, n);
    buf_append_node_path(&base, root);
    if (full.len == base.len && memcmp(full.data, base.data, full.len) == 0) {
        /* empty */
    } else if (base.len == 1 && base.data[0] == '/') {
        if (full.len > 1 && full.data[0] == '/') {
            buf_append(b, full.data + 1, full.len - 1);
        } else {
            buf_append(b, full.data, full.len);
        }
    } else if (full.len > base.len + 1 && memcmp(full.data, base.data, base.len) == 0 && full.data[base.len] == '/') {
        buf_append(b, full.data + base.len + 1, full.len - base.len - 1);
    } else {
        buf_append(b, full.data, full.len);
    }
    buf_free(&full);
    buf_free(&base);
}

/* ── Summary (text) ───────────────────────────────────────────────────────── */

void display_summary(FILE *out, const ScanResult *res, DiskInfo disk, int top_n, time_t now) {
    if (now == 0) now = time(NULL);
    struct tm lt;
    localtime_r(&now, &lt);
    char tbuf[32];
    strftime(tbuf, sizeof(tbuf), "%Y-%m-%d %H:%M:%S", &lt);

    fprintf(out, "RAPPORT DISQUE - %s\n", tbuf);
    if (!res || !res->root) {
        fprintf(out, "  (aucune donnée)\n");
        return;
    }

    const Node *root = res->root;
    Buf tmp, sz;
    buf_init(&tmp, 256);
    buf_init(&sz, 32);

    buf_append_node_path(&tmp, root);
    Buf clean;
    buf_init(&clean, 256);
    buf_append_textsafe(&clean, tmp.data, tmp.len);
    fprintf(out, "Dossier : %s\n", clean.data ? clean.data : "");

    buf_clear(&sz);
    buf_append_size(&sz, root->size);
    fprintf(out, "Taille  : %s  (%d fichiers, %d dossiers)\n", sz.data, root->file_count, root->dir_count);

    if (disk.total > 0) {
        int64_t pct = disk.used * 100 / disk.total;
        Buf su, st, sa;
        buf_init(&su, 32); buf_init(&st, 32); buf_init(&sa, 32);
        buf_append_size(&su, disk.used);
        buf_append_size(&st, disk.total);
        buf_append_size(&sa, disk.avail);
        fprintf(out, "Disque  : %s utilisé / %s total (%lld%%)\n", su.data, st.data, (long long)pct);
        fprintf(out, "Libre   : %s\n", sa.data);
        fprintf(out, "Part de ce dossier dans le disque : %lld%%\n", (long long)(root->size * 100 / disk.total));
        buf_free(&su); buf_free(&st); buf_free(&sa);
    }

    if (root->recent_bytes > 0) {
        buf_clear(&sz);
        buf_append_size(&sz, root->recent_bytes);
        fprintf(out, "Modifié depuis 24 h : %s\n", sz.data);
    }

    if (res->error_count > 0) {
        fprintf(out, "\n⚠ SCAN INCOMPLET : %lld dossier(s) illisible(s) — les tailles sont sous-estimées (relancer avec sudo ?)\n",
                (long long)res->error_count);
        for (size_t i = 0; i < res->errors_len; i++) {
            if (i >= 10) {
                fprintf(out, "  … et %lld autre(s)\n", (long long)(res->error_count - 10));
                break;
            }
            buf_clear(&clean);
            buf_append_textsafe(&clean, res->errors[i].path, strlen(res->errors[i].path));
            fprintf(out, "  %s : %s\n", clean.data ? clean.data : "", res->errors[i].err);
        }
    }
    fputc('\n', out);

    /* Top subdirectories */
    Node **dirs = NULL;
    size_t ndirs = 0;
    if (root->children_len > 0) {
        dirs = malloc(root->children_len * sizeof(Node *));
        if (dirs) {
            for (size_t i = 0; i < root->children_len; i++) {
                if (root->children[i]->is_dir) dirs[ndirs++] = root->children[i];
            }
            if (ndirs > 1) qsort(dirs, ndirs, sizeof(Node *), cmp_node_size_desc);
        }
    }

    fprintf(out, "TOP SOUS-DOSSIERS :\n");
    for (size_t i = 0; i < ndirs && (int)i < top_n; i++) {
        buf_clear(&sz);
        buf_append_size(&sz, dirs[i]->size);
        buf_clear(&clean);
        buf_append_textsafe(&clean, dirs[i]->name, dirs[i]->name_len);
        fprintf(out, "  %10s  %s/%s\n", sz.data, clean.data ? clean.data : "", incomplete_mark(dirs[i]));
    }
    if (ndirs == 0) {
        fprintf(out, "  (aucun)\n");
    }
    fputc('\n', out);
    free(dirs);

    /* Top files */
    Node **tfiles = res->top_files;
    size_t ntfiles = res->top_files_len;
    bool own_tfiles = false;
    if ((size_t)top_n > ntfiles && root->file_count > (int32_t)ntfiles) {
        tfiles = collect_top_files(root, (size_t)top_n, &ntfiles);
        own_tfiles = true;
    }

    fprintf(out, "TOP FICHIERS :\n");
    for (size_t i = 0; i < ntfiles && (int)i < top_n; i++) {
        buf_clear(&sz);
        buf_append_size(&sz, tfiles[i]->size);
        buf_clear(&tmp);
        append_rel_path(&tmp, root, tfiles[i]);
        buf_clear(&clean);
        buf_append_textsafe(&clean, tmp.data, tmp.len);
        const char *shared = (tfiles[i]->flags & FLAG_HARDLINK) ? "  (lien dur)" : "";
        fprintf(out, "  %10s  %s%s\n", sz.data, clean.data ? clean.data : "", shared);
    }
    if (ntfiles == 0) {
        fprintf(out, "  (aucun)\n");
    }

    if (own_tfiles) free(tfiles);
    buf_free(&tmp);
    buf_free(&sz);
    buf_free(&clean);
}

/* ── Summary (JSON) ───────────────────────────────────────────────────────── */

static void format_rfc3339(time_t t, char *out, size_t out_sz) {
    struct tm lt;
    localtime_r(&t, &lt);
    char base[32];
    strftime(base, sizeof(base), "%Y-%m-%dT%H:%M:%S", &lt);
    long gmtoff = lt.tm_gmtoff;
    if (gmtoff == 0) {
        snprintf(out, out_sz, "%sZ", base);
    } else {
        char sign = gmtoff >= 0 ? '+' : '-';
        if (gmtoff < 0) gmtoff = -gmtoff;
        snprintf(out, out_sz, "%s%c%02ld:%02ld", base, sign, gmtoff / 3600, (gmtoff % 3600) / 60);
    }
}

int display_summary_json(FILE *out, const ScanResult *res, DiskInfo disk, int top_n, time_t now) {
    if (!res || !res->root) return -1;
    if (now == 0) now = time(NULL);
    const Node *root = res->root;

    Buf b, pbuf;
    buf_init(&b, 4096);
    buf_init(&pbuf, 256);

    char tbuf[64];
    format_rfc3339(now, tbuf, sizeof(tbuf));

    buf_append_str(&b, "{\n  \"time\": ");
    buf_append_json_str(&b, tbuf, strlen(tbuf));
    buf_append_str(&b, ",\n  \"path\": ");
    buf_clear(&pbuf);
    buf_append_node_path(&pbuf, root);
    buf_append_json_str(&b, pbuf.data, pbuf.len);
    buf_append_printf(&b, ",\n  \"bytes\": %lld,\n  \"files\": %d,\n  \"dirs\": %d,\n  \"recent_bytes_24h\": %lld",
                      (long long)root->size, root->file_count, root->dir_count, (long long)root->recent_bytes);

    if (disk.total > 0) {
        buf_append_printf(&b, ",\n  \"disk\": {\n    \"total_bytes\": %lld,\n    \"used_bytes\": %lld,\n    \"avail_bytes\": %lld\n  }",
                          (long long)disk.total, (long long)disk.used, (long long)disk.avail);
    }

    buf_append_printf(&b, ",\n  \"incomplete\": %s,\n  \"unreadable_count\": %lld,\n  \"unreadable\": [",
                      node_incomplete(root) ? "true" : "false", (long long)res->error_count);

    for (size_t i = 0; i < res->errors_len; i++) {
        buf_append_str(&b, i == 0 ? "\n    {" : ",\n    {");
        buf_append_str(&b, "\n      \"path\": ");
        buf_append_json_str(&b, res->errors[i].path, strlen(res->errors[i].path));
        buf_append_str(&b, ",\n      \"error\": ");
        buf_append_json_str(&b, res->errors[i].err, strlen(res->errors[i].err));
        buf_append_str(&b, "\n    }");
    }
    if (res->errors_len > 0) buf_append_str(&b, "\n  ");
    buf_append_str(&b, "],\n  \"top_dirs\": [");

    Node **dirs = NULL;
    size_t ndirs = 0;
    if (root->children_len > 0) {
        dirs = malloc(root->children_len * sizeof(Node *));
        if (dirs) {
            for (size_t i = 0; i < root->children_len; i++) {
                if (root->children[i]->is_dir) dirs[ndirs++] = root->children[i];
            }
            if (ndirs > 1) qsort(dirs, ndirs, sizeof(Node *), cmp_node_size_desc);
        }
    }
    size_t show_dirs = ndirs < (size_t)top_n ? ndirs : (size_t)top_n;
    for (size_t i = 0; i < show_dirs; i++) {
        Node *c = dirs[i];
        buf_append_str(&b, i == 0 ? "\n    {" : ",\n    {");
        buf_append_str(&b, "\n      \"path\": ");
        buf_clear(&pbuf);
        buf_append_node_path(&pbuf, c);
        buf_append_json_str(&b, pbuf.data, pbuf.len);
        buf_append_printf(&b, ",\n      \"bytes\": %lld,\n      \"freeable_bytes\": %lld",
                          (long long)c->size, (long long)node_freeable(c));
        if (c->file_count != 0) buf_append_printf(&b, ",\n      \"files\": %d", c->file_count);
        if (c->dir_count != 0)  buf_append_printf(&b, ",\n      \"dirs\": %d", c->dir_count);
        if (node_incomplete(c)) buf_append_str(&b, ",\n      \"incomplete\": true");
        buf_append_str(&b, "\n    }");
    }
    if (show_dirs > 0) buf_append_str(&b, "\n  ");
    buf_append_str(&b, "],\n  \"top_files\": [");
    free(dirs);

    Node **tfiles = res->top_files;
    size_t ntfiles = res->top_files_len;
    bool own_tfiles = false;
    if ((size_t)top_n > ntfiles && root->file_count > (int32_t)ntfiles) {
        tfiles = collect_top_files(root, (size_t)top_n, &ntfiles);
        own_tfiles = true;
    }
    size_t show_files = ntfiles < (size_t)top_n ? ntfiles : (size_t)top_n;
    for (size_t i = 0; i < show_files; i++) {
        Node *f = tfiles[i];
        buf_append_str(&b, i == 0 ? "\n    {" : ",\n    {");
        buf_append_str(&b, "\n      \"path\": ");
        buf_clear(&pbuf);
        buf_append_node_path(&pbuf, f);
        buf_append_json_str(&b, pbuf.data, pbuf.len);
        buf_append_printf(&b, ",\n      \"bytes\": %lld,\n      \"freeable_bytes\": %lld",
                          (long long)f->size, (long long)node_freeable(f));
        buf_append_str(&b, "\n    }");
    }
    if (show_files > 0) buf_append_str(&b, "\n  ");
    buf_append_str(&b, "]\n}\n");

    if (own_tfiles) free(tfiles);
    size_t written = fwrite(b.data, 1, b.len, out);
    int rc = (written == b.len && !b.oom) ? 0 : -1;
    buf_free(&b);
    buf_free(&pbuf);
    return rc;
}

/* ── Tree view ────────────────────────────────────────────────────────────── */

static void print_tree_node(FILE *out, const Node *node, int64_t root_size,
                            const char *prefix, size_t prefix_len,
                            int depth, bool is_root, bool is_last, int max_depth,
                            Buf *line, Buf *sz, Buf *clean) {
    int64_t size = tree_display_size(node);

    buf_clear(sz);
    buf_append_size(sz, size);

    buf_clear(line);
    for (size_t i = sz->len; i < 10; i++) buf_append_char(line, ' ');
    buf_append(line, sz->data, sz->len);
    buf_append(line, "  ", 2);

    double pct = root_size > 0 ? ((double)size * 100.0 / (double)root_size) : 0.0;
    buf_append_printf(line, "%5.1f%%  ", pct);

    if (depth > 0) {
        buf_append(line, prefix, prefix_len);
        if (is_last) {
            buf_append_str(line, "└── "); /* └──  */
        } else {
            buf_append_str(line, "├── "); /* ├──  */
        }
    }

    if (is_root) {
        buf_append_char(line, '.');
    } else {
        buf_clear(clean);
        buf_append_textsafe(clean, node->name, node->name_len);
        buf_append(line, clean->data, clean->len);
    }
    if (node->is_dir) buf_append_char(line, '/');
    buf_append_str(line, incomplete_mark(node));
    buf_append_char(line, '\n');

    fwrite(line->data, 1, line->len, out);

    if (depth >= max_depth || node->children_len == 0) return;

    Node **sorted = malloc(node->children_len * sizeof(Node *));
    if (!sorted) return;
    memcpy(sorted, node->children, node->children_len * sizeof(Node *));
    if (node->children_len > 1) {
        qsort(sorted, node->children_len, sizeof(Node *), cmp_tree_child_desc);
    }

    Buf child_prefix;
    buf_init(&child_prefix, prefix_len + 16);
    if (depth > 0) {
        buf_append(&child_prefix, prefix, prefix_len);
        if (is_last) {
            buf_append_str(&child_prefix, "    ");
        } else {
            buf_append_str(&child_prefix, "│   "); /* │    */
        }
    }

    for (size_t i = 0; i < node->children_len; i++) {
        print_tree_node(out, sorted[i], root_size,
                        child_prefix.data ? child_prefix.data : "", child_prefix.len,
                        depth + 1, false, i + 1 == node->children_len, max_depth,
                        line, sz, clean);
    }

    buf_free(&child_prefix);
    free(sorted);
}

void display_tree(FILE *out, const Node *root, int max_depth) {
    if (!root) return;
    Buf pbuf, clean, line, sz;
    buf_init(&pbuf, 256);
    buf_init(&clean, 256);
    buf_init(&line, 512);
    buf_init(&sz, 32);

    buf_append_node_path(&pbuf, root);
    buf_append_textsafe(&clean, pbuf.data, pbuf.len);
    fprintf(out, "TREE SIZE VIEW (depth=%d) - %s\n\n", max_depth, clean.data ? clean.data : "");

    print_tree_node(out, root, tree_display_size(root), "", 0, 0, true, false, max_depth, &line, &sz, &clean);

    buf_free(&pbuf);
    buf_free(&clean);
    buf_free(&line);
    buf_free(&sz);
}
