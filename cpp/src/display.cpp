#include "common.hpp"

#include <algorithm>
#include <cstdio>
#include <cstring>

namespace de {

namespace {

const char *incomplete_mark(const Node *n) noexcept {
    if (n->flags & FLAG_UNREADABLE) return "  ⚠ illisible";
    if (n->flags & FLAG_PARTIAL)    return "  ⚠ incomplet";
    return "";
}

int64_t tree_display_size(const Node *n) noexcept {
    return n->is_dir ? (n->size - n->own_size) : n->size;
}

std::string rel_path(const Node *root, const Node *n) {
    std::string full = node_path_str(n);
    std::string base = node_path_str(root);
    if (full == base) return {};
    if (base == "/") return (!full.empty() && full[0] == '/') ? full.substr(1) : full;
    if (full.size() > base.size() + 1 && full.compare(0, base.size(), base) == 0 && full[base.size()] == '/') {
        return full.substr(base.size() + 1);
    }
    return full;
}

std::string format_rfc3339(time_t t) {
    struct tm lt;
    ::localtime_r(&t, &lt);
    char base[32];
    std::strftime(base, sizeof(base), "%Y-%m-%dT%H:%M:%S", &lt);
    long gmtoff = lt.tm_gmtoff;
    char out[64];
    if (gmtoff == 0) {
        std::snprintf(out, sizeof(out), "%sZ", base);
    } else {
        char sign = gmtoff >= 0 ? '+' : '-';
        if (gmtoff < 0) gmtoff = -gmtoff;
        std::snprintf(out, sizeof(out), "%s%c%02ld:%02ld", base, sign, gmtoff / 3600, (gmtoff % 3600) / 60);
    }
    return out;
}

void print_tree_node(FILE *out, const Node *node, int64_t root_size,
                     std::string_view prefix, int depth, bool is_root, bool is_last, int max_depth,
                     std::string &line, std::string &sz, std::string &clean) {
    int64_t size = tree_display_size(node);
    sz.clear();
    append_size(sz, size);

    line.clear();
    if (sz.size() < 10) line.append(10 - sz.size(), ' ');
    line.append(sz);
    line.append("  ");

    double pct = root_size > 0 ? (static_cast<double>(size) * 100.0 / static_cast<double>(root_size)) : 0.0;
    char pbuf[32];
    int pn = std::snprintf(pbuf, sizeof(pbuf), "%5.1f%%  ", pct);
    if (pn > 0) line.append(pbuf, static_cast<size_t>(pn));

    if (depth > 0) {
        line.append(prefix);
        line.append(is_last ? "└── " : "├── ");
    }
    if (is_root) {
        line.push_back('.');
    } else {
        clean.clear();
        append_textsafe(clean, node->name_view());
        line.append(clean);
    }
    if (node->is_dir) line.push_back('/');
    line.append(incomplete_mark(node));
    line.push_back('\n');

    std::fwrite(line.data(), 1, line.size(), out);

    if (depth >= max_depth || node->children_len == 0) return;

    std::vector<const Node *> sorted(node->children, node->children + node->children_len);
    std::stable_sort(sorted.begin(), sorted.end(), [](const Node *a, const Node *b) {
        return tree_display_size(a) > tree_display_size(b);
    });

    std::string child_prefix;
    if (depth > 0) {
        child_prefix.reserve(prefix.size() + 8);
        child_prefix.append(prefix);
        child_prefix.append(is_last ? "    " : "│   ");
    }
    for (size_t i = 0; i < sorted.size(); i++) {
        print_tree_node(out, sorted[i], root_size, child_prefix, depth + 1, false,
                        i + 1 == sorted.size(), max_depth, line, sz, clean);
    }
}

} // namespace

void display_summary(FILE *out, const ScanResult &res, DiskInfo disk, int top_n, time_t now) {
    if (now == 0) now = std::time(nullptr);
    struct tm lt;
    ::localtime_r(&now, &lt);
    char tbuf[32];
    std::strftime(tbuf, sizeof(tbuf), "%Y-%m-%d %H:%M:%S", &lt);

    std::fprintf(out, "RAPPORT DISQUE - %s\n", tbuf);
    if (!res.root) {
        std::fprintf(out, "  (aucune donnée)\n");
        return;
    }

    const Node *root = res.root;
    std::string clean, sz;
    append_textsafe(clean, node_path_str(root));
    std::fprintf(out, "Dossier : %s\n", clean.c_str());

    append_size(sz, root->size);
    std::fprintf(out, "Taille  : %s  (%d fichiers, %d dossiers)\n", sz.c_str(), root->file_count, root->dir_count);

    if (disk.total > 0) {
        int64_t pct = disk.used * 100 / disk.total;
        std::string su, st, sa;
        append_size(su, disk.used);
        append_size(st, disk.total);
        append_size(sa, disk.avail);
        std::fprintf(out, "Disque  : %s utilisé / %s total (%lld%%)\n", su.c_str(), st.c_str(), (long long)pct);
        std::fprintf(out, "Libre   : %s\n", sa.c_str());
        std::fprintf(out, "Part de ce dossier dans le disque : %lld%%\n", (long long)(root->size * 100 / disk.total));
    }
    if (root->recent_bytes > 0) {
        sz.clear();
        append_size(sz, root->recent_bytes);
        std::fprintf(out, "Modifié depuis 24 h : %s\n", sz.c_str());
    }
    if (res.error_count > 0) {
        std::fprintf(out, "\n⚠ SCAN INCOMPLET : %lld dossier(s) illisible(s) — les tailles sont sous-estimées (relancer avec sudo ?)\n",
                     (long long)res.error_count);
        for (size_t i = 0; i < res.errors.size(); i++) {
            if (i >= 10) {
                std::fprintf(out, "  … et %lld autre(s)\n", (long long)(res.error_count - 10));
                break;
            }
            clean.clear();
            append_textsafe(clean, res.errors[i].path);
            std::fprintf(out, "  %s : %s\n", clean.c_str(), res.errors[i].err.c_str());
        }
    }
    std::fputc('\n', out);

    std::vector<const Node *> dirs;
    for (uint32_t i = 0; i < root->children_len; i++) {
        if (root->children[i]->is_dir) dirs.push_back(root->children[i]);
    }
    std::stable_sort(dirs.begin(), dirs.end(), [](const Node *a, const Node *b) { return a->size > b->size; });

    std::fprintf(out, "TOP SOUS-DOSSIERS :\n");
    for (size_t i = 0; i < dirs.size() && static_cast<int>(i) < top_n; i++) {
        sz.clear(); append_size(sz, dirs[i]->size);
        clean.clear(); append_textsafe(clean, dirs[i]->name_view());
        std::fprintf(out, "  %10s  %s/%s\n", sz.c_str(), clean.c_str(), incomplete_mark(dirs[i]));
    }
    if (dirs.empty()) std::fprintf(out, "  (aucun)\n");
    std::fputc('\n', out);

    std::vector<Node *> extra_top;
    const std::vector<Node *> *tf = &res.top_files;
    if (static_cast<size_t>(top_n) > res.top_files.size() && root->file_count > static_cast<int32_t>(res.top_files.size())) {
        extra_top = collect_top_files(root, static_cast<size_t>(top_n));
        tf = &extra_top;
    }

    std::fprintf(out, "TOP FICHIERS :\n");
    for (size_t i = 0; i < tf->size() && static_cast<int>(i) < top_n; i++) {
        const Node *f = (*tf)[i];
        sz.clear(); append_size(sz, f->size);
        clean.clear(); append_textsafe(clean, rel_path(root, f));
        const char *shared = (f->flags & FLAG_HARDLINK) ? "  (lien dur)" : "";
        std::fprintf(out, "  %10s  %s%s\n", sz.c_str(), clean.c_str(), shared);
    }
    if (tf->empty()) std::fprintf(out, "  (aucun)\n");
}

int display_summary_json(FILE *out, const ScanResult &res, DiskInfo disk, int top_n, time_t now) {
    if (!res.root) return -1;
    if (now == 0) now = std::time(nullptr);
    const Node *root = res.root;

    std::string b;
    b.reserve(4096);
    std::string pbuf;
    char num[128];

    b += "{\n  \"time\": ";
    append_json_str(b, format_rfc3339(now));
    b += ",\n  \"path\": ";
    pbuf.clear(); append_node_path(pbuf, root);
    append_json_str(b, pbuf);
    std::snprintf(num, sizeof(num), ",\n  \"bytes\": %lld,\n  \"files\": %d,\n  \"dirs\": %d,\n  \"recent_bytes_24h\": %lld",
                  (long long)root->size, root->file_count, root->dir_count, (long long)root->recent_bytes);
    b += num;

    if (disk.total > 0) {
        std::snprintf(num, sizeof(num), ",\n  \"disk\": {\n    \"total_bytes\": %lld,\n    \"used_bytes\": %lld,\n    \"avail_bytes\": %lld\n  }",
                      (long long)disk.total, (long long)disk.used, (long long)disk.avail);
        b += num;
    }

    std::snprintf(num, sizeof(num), ",\n  \"incomplete\": %s,\n  \"unreadable_count\": %lld,\n  \"unreadable\": [",
                  root->incomplete() ? "true" : "false", (long long)res.error_count);
    b += num;

    for (size_t i = 0; i < res.errors.size(); i++) {
        b += (i == 0 ? "\n    {" : ",\n    {");
        b += "\n      \"path\": ";
        append_json_str(b, res.errors[i].path);
        b += ",\n      \"error\": ";
        append_json_str(b, res.errors[i].err);
        b += "\n    }";
    }
    if (!res.errors.empty()) b += "\n  ";
    b += "],\n  \"top_dirs\": [";

    std::vector<const Node *> dirs;
    for (uint32_t i = 0; i < root->children_len; i++) {
        if (root->children[i]->is_dir) dirs.push_back(root->children[i]);
    }
    std::stable_sort(dirs.begin(), dirs.end(), [](const Node *a, const Node *b) { return a->size > b->size; });

    size_t show_dirs = std::min(dirs.size(), static_cast<size_t>(top_n));
    for (size_t i = 0; i < show_dirs; i++) {
        const Node *c = dirs[i];
        b += (i == 0 ? "\n    {" : ",\n    {");
        b += "\n      \"path\": ";
        pbuf.clear(); append_node_path(pbuf, c);
        append_json_str(b, pbuf);
        std::snprintf(num, sizeof(num), ",\n      \"bytes\": %lld,\n      \"freeable_bytes\": %lld",
                      (long long)c->size, (long long)c->freeable());
        b += num;
        if (c->file_count != 0) { std::snprintf(num, sizeof(num), ",\n      \"files\": %d", c->file_count); b += num; }
        if (c->dir_count != 0)  { std::snprintf(num, sizeof(num), ",\n      \"dirs\": %d", c->dir_count); b += num; }
        if (c->incomplete())    { b += ",\n      \"incomplete\": true"; }
        b += "\n    }";
    }
    if (show_dirs > 0) b += "\n  ";
    b += "],\n  \"top_files\": [";

    std::vector<Node *> extra_top;
    const std::vector<Node *> *tf = &res.top_files;
    if (static_cast<size_t>(top_n) > res.top_files.size() && root->file_count > static_cast<int32_t>(res.top_files.size())) {
        extra_top = collect_top_files(root, static_cast<size_t>(top_n));
        tf = &extra_top;
    }
    size_t show_files = std::min(tf->size(), static_cast<size_t>(top_n));
    for (size_t i = 0; i < show_files; i++) {
        const Node *f = (*tf)[i];
        b += (i == 0 ? "\n    {" : ",\n    {");
        b += "\n      \"path\": ";
        pbuf.clear(); append_node_path(pbuf, f);
        append_json_str(b, pbuf);
        std::snprintf(num, sizeof(num), ",\n      \"bytes\": %lld,\n      \"freeable_bytes\": %lld",
                      (long long)f->size, (long long)f->freeable());
        b += num;
        b += "\n    }";
    }
    if (show_files > 0) b += "\n  ";
    b += "]\n}\n";

    return std::fwrite(b.data(), 1, b.size(), out) == b.size() ? 0 : -1;
}

void display_tree(FILE *out, const Node *root, int max_depth) {
    if (!root) return;
    std::string clean, line, sz;
    append_textsafe(clean, node_path_str(root));
    std::fprintf(out, "TREE SIZE VIEW (depth=%d) - %s\n\n", max_depth, clean.c_str());
    print_tree_node(out, root, tree_display_size(root), {}, 0, true, false, max_depth, line, sz, clean);
}

} // namespace de
