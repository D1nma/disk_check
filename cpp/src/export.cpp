#include "common.hpp"

#include <algorithm>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <unordered_set>

namespace de {

/* ── ncdu Write ───────────────────────────────────────────────────────────── */

namespace {

void ncdu_append_info(std::string &b, const Node *n, bool is_root, uint64_t &last_dev) {
    b += "{\"name\":";
    append_json_str(b, n->name_view());
    int64_t own = n->is_dir ? n->own_size : n->size;
    char num[96];
    if (own > 0) {
        std::snprintf(num, sizeof(num), ",\"asize\":%lld,\"dsize\":%lld", (long long)own, (long long)own);
        b += num;
    }
    if (n->is_dir && !is_root && (n->flags & FLAG_MOUNT_ROOT)) {
        last_dev++;
        std::snprintf(num, sizeof(num), ",\"dev\":%llu", (unsigned long long)last_dev);
        b += num;
    }
    if (n->mod_time > 0) {
        std::snprintf(num, sizeof(num), ",\"mtime\":%lld", (long long)n->mod_time);
        b += num;
    }
    if (n->flags & FLAG_UNREADABLE) {
        b += ",\"read_error\":true";
    }
    b.push_back('}');
}

struct NcduFrame {
    const Node *n;
    uint32_t idx;
};

} // namespace

int write_ncdu(FILE *out, const Node *root, const NcduMeta &meta) {
    if (!root) return -1;
    std::string_view progname = meta.progname.empty() ? std::string_view("disk-explorer") : std::string_view(meta.progname);
    int64_t ts = meta.timestamp != 0 ? meta.timestamp : static_cast<int64_t>(std::time(nullptr));

    std::string b;
    b.reserve(4096);
    char num[128];
    b += "[1,2,{\"progname\":";
    append_json_str(b, progname);
    if (!meta.progver.empty()) {
        b += ",\"progver\":";
        append_json_str(b, meta.progver);
    }
    std::snprintf(num, sizeof(num), ",\"timestamp\":%lld", (long long)ts);
    b += num;
    if (!meta.host.empty()) {
        b += ",\"de_host\":";
        append_json_str(b, meta.host);
    }
    if (meta.fs_total > 0) {
        std::snprintf(num, sizeof(num), ",\"de_fs_total\":%lld,\"de_fs_used\":%lld,\"de_fs_avail\":%lld",
                      (long long)meta.fs_total, (long long)meta.fs_used, (long long)meta.fs_avail);
        b += num;
    }
    b += "},\n";
    if (root->is_dir) b.push_back('[');
    uint64_t last_dev = 0;
    ncdu_append_info(b, root, true, last_dev);
    if (std::fwrite(b.data(), 1, b.size(), out) != b.size()) return -1;

    if (root->is_dir) {
        std::vector<NcduFrame> stack;
        stack.reserve(64);
        stack.push_back({root, 0});
        while (!stack.empty()) {
            auto &f = stack.back();
            if (f.idx == f.n->children_len) {
                if (std::fputc(']', out) == EOF) return -1;
                stack.pop_back();
                continue;
            }
            const Node *c = f.n->children[f.idx++];
            if (!c) continue;
            b.clear();
            b += ",\n";
            if (c->is_dir) b.push_back('[');
            ncdu_append_info(b, c, false, last_dev);
            if (std::fwrite(b.data(), 1, b.size(), out) != b.size()) return -1;
            if (c->is_dir) stack.push_back({c, 0});
        }
    }
    return std::fwrite("]\n", 1, 2, out) == 2 ? 0 : -1;
}

/* ── ncdu Read ────────────────────────────────────────────────────────────── */

namespace {

int hex_val(char c) noexcept {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

void append_utf8_cp(std::string &b, uint32_t cp) {
    if (cp < 0x80) {
        b.push_back(static_cast<char>(cp));
    } else if (cp < 0x800) {
        b.push_back(static_cast<char>(0xC0 | (cp >> 6)));
        b.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
    } else if (cp < 0x10000) {
        b.push_back(static_cast<char>(0xE0 | (cp >> 12)));
        b.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
        b.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
    } else if (cp <= 0x10FFFF) {
        b.push_back(static_cast<char>(0xF0 | (cp >> 18)));
        b.push_back(static_cast<char>(0x80 | ((cp >> 12) & 0x3F)));
        b.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
        b.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
    } else {
        b.append("\xEF\xBF\xBD", 3);
    }
}

struct JsonParser {
    std::string_view src;
    size_t pos = 0;
    BumpArena *arena = nullptr;
    std::string *err_out = nullptr;
    bool has_err = false;
    int depth = 0;

    void set_err(const char *msg) {
        if (!has_err) {
            has_err = true;
            if (err_out) *err_out = std::string("import ncdu : ") + msg;
        }
    }
    void skip_ws() {
        while (pos < src.size() && (src[pos] == ' ' || src[pos] == '\t' || src[pos] == '\r' || src[pos] == '\n')) pos++;
    }
    bool expect(char ch) {
        skip_ws();
        if (pos >= src.size() || src[pos] != ch) { set_err("JSON tronqué ou invalide"); return false; }
        pos++;
        return true;
    }
    bool parse_string(std::string &out) {
        out.clear();
        if (!expect('"')) return false;
        while (pos < src.size()) {
            unsigned char c = static_cast<unsigned char>(src[pos++]);
            if (c == '"') return true;
            if (c < 0x20) { set_err("caractère de contrôle dans une chaîne JSON"); return false; }
            if (c != '\\') { out.push_back(static_cast<char>(c)); continue; }
            if (pos >= src.size()) { set_err("chaîne JSON tronquée"); return false; }
            char esc = src[pos++];
            switch (esc) {
            case '"':  out.push_back('"'); break;
            case '\\': out.push_back('\\'); break;
            case '/':  out.push_back('/'); break;
            case 'b':  out.push_back('\b'); break;
            case 'f':  out.push_back('\f'); break;
            case 'n':  out.push_back('\n'); break;
            case 'r':  out.push_back('\r'); break;
            case 't':  out.push_back('\t'); break;
            case 'u': {
                if (pos + 4 > src.size()) { set_err("\\u tronqué"); return false; }
                uint32_t cp = 0;
                for (int i = 0; i < 4; i++) {
                    int hv = hex_val(src[pos++]);
                    if (hv < 0) { set_err("\\u invalide"); return false; }
                    cp = (cp << 4) | static_cast<uint32_t>(hv);
                }
                if (cp >= 0xD800 && cp <= 0xDBFF && pos + 6 <= src.size() &&
                    src[pos] == '\\' && src[pos + 1] == 'u') {
                    uint32_t low = 0; bool ok = true;
                    for (int i = 0; i < 4; i++) {
                        int hv = hex_val(src[pos + 2 + i]);
                        if (hv < 0) { ok = false; break; }
                        low = (low << 4) | static_cast<uint32_t>(hv);
                    }
                    if (ok && low >= 0xDC00 && low <= 0xDFFF) {
                        pos += 6;
                        cp = 0x10000 + (((cp - 0xD800) << 10) | (low - 0xDC00));
                    }
                }
                append_utf8_cp(out, cp);
                break;
            }
            default: set_err("échappement JSON inconnu"); return false;
            }
        }
        set_err("chaîne JSON non fermée");
        return false;
    }
    bool parse_i64(int64_t &out) {
        skip_ws();
        if (pos >= src.size()) { set_err("nombre attendu"); return false; }
        size_t start = pos;
        if (src[pos] == '-') pos++;
        if (pos >= src.size() || !std::isdigit(static_cast<unsigned char>(src[pos]))) {
            set_err("nombre JSON invalide"); return false;
        }
        while (pos < src.size() && std::isdigit(static_cast<unsigned char>(src[pos]))) pos++;
        if (pos < src.size() && (src[pos] == '.' || src[pos] == 'e' || src[pos] == 'E')) {
            while (pos < src.size() && (std::isdigit(static_cast<unsigned char>(src[pos])) ||
                   src[pos] == '.' || src[pos] == 'e' || src[pos] == 'E' || src[pos] == '+' || src[pos] == '-')) pos++;
        }
        std::string tmp(src.substr(start, pos - start));
        out = std::strtoll(tmp.c_str(), nullptr, 10);
        return true;
    }
    bool parse_bool(bool &out) {
        skip_ws();
        if (src.substr(pos, 4) == "true")  { pos += 4; out = true;  return true; }
        if (src.substr(pos, 5) == "false") { pos += 5; out = false; return true; }
        set_err("booléen attendu");
        return false;
    }
    bool skip_value() {
        skip_ws();
        if (pos >= src.size()) { set_err("valeur JSON manquante"); return false; }
        if (++depth > 512) { set_err("profondeur JSON excessive"); return false; }
        char c = src[pos];
        bool ok = false;
        if (c == '"') {
            std::string tmp; ok = parse_string(tmp);
        } else if (c == '{') {
            pos++; skip_ws();
            if (pos < src.size() && src[pos] == '}') { pos++; ok = true; }
            else {
                std::string k; ok = true;
                for (;;) {
                    if (!parse_string(k) || !expect(':') || !skip_value()) { ok = false; break; }
                    skip_ws();
                    if (pos < src.size() && src[pos] == ',') { pos++; continue; }
                    if (pos < src.size() && src[pos] == '}') { pos++; break; }
                    set_err("objet JSON tronqué"); ok = false; break;
                }
            }
        } else if (c == '[') {
            pos++; skip_ws();
            if (pos < src.size() && src[pos] == ']') { pos++; ok = true; }
            else {
                ok = true;
                for (;;) {
                    if (!skip_value()) { ok = false; break; }
                    skip_ws();
                    if (pos < src.size() && src[pos] == ',') { pos++; continue; }
                    if (pos < src.size() && src[pos] == ']') { pos++; break; }
                    set_err("tableau JSON tronqué"); ok = false; break;
                }
            }
        } else if (src.substr(pos, 4) == "true") { pos += 4; ok = true; }
        else if (src.substr(pos, 5) == "false") { pos += 5; ok = true; }
        else if (src.substr(pos, 4) == "null") { pos += 4; ok = true; }
        else { int64_t d; ok = parse_i64(d); }
        depth--;
        return ok;
    }
    bool parse_info_obj(Node *node) {
        if (!expect('{')) return false;
        skip_ws();
        if (pos < src.size() && src[pos] == '}') { pos++; return true; }
        std::string key, val;
        int64_t asize = 0, dsize = 0;
        bool has_dsize = false, has_asize = false, has_name = false;
        for (;;) {
            if (!parse_string(key) || !expect(':')) return false;
            if (key == "name") {
                if (!parse_string(val)) return false;
                node->name = arena->strdup_view(val);
                node->name_len = static_cast<uint32_t>(val.size());
                has_name = true;
            } else if (key == "dsize") {
                if (!parse_i64(dsize)) return false;
                has_dsize = true;
            } else if (key == "asize") {
                if (!parse_i64(asize)) return false;
                has_asize = true;
            } else if (key == "mtime") {
                if (!parse_i64(node->mod_time)) return false;
            } else if (key == "read_error") {
                bool re = false;
                if (!parse_bool(re)) return false;
                if (re) node->flags |= FLAG_UNREADABLE;
            } else if (key == "dev") {
                int64_t dev = 0;
                if (!parse_i64(dev)) return false;
                if (dev > 0) node->flags |= FLAG_MOUNT_ROOT;
            } else {
                if (!skip_value()) return false;
            }
            skip_ws();
            if (pos < src.size() && src[pos] == ',') { pos++; continue; }
            if (pos < src.size() && src[pos] == '}') { pos++; break; }
            set_err("objet d'entrée tronqué");
            return false;
        }
        if (!has_name) { set_err("entrée sans nom"); return false; }
        int64_t sz = has_dsize ? dsize : (has_asize ? asize : 0);
        if (sz < 0) sz = 0;
        node->size = sz;
        node->own_size = sz;
        return true;
    }
    Node *parse_entry(Node *parent) {
        skip_ws();
        if (pos >= src.size()) { set_err("entrée tronquée"); return nullptr; }
        if (++depth > 512) { set_err("profondeur excessive"); return nullptr; }
        Node *n = static_cast<Node *>(arena->alloc(sizeof(Node), alignof(Node)));
        new (n) Node{};
        n->parent = parent;
        if (src[pos] == '{') {
            n->is_dir = false;
            if (!parse_info_obj(n)) { depth--; return nullptr; }
            n->file_count = 1;
            depth--;
            return n;
        }
        if (src[pos] == '[') {
            pos++;
            n->is_dir = true;
            if (!parse_info_obj(n)) { depth--; return nullptr; }
            int64_t own = n->own_size, files = 0, dirs = 0, total = own;
            std::vector<Node *> kids;
            for (;;) {
                skip_ws();
                if (pos < src.size() && src[pos] == ']') { pos++; break; }
                if (pos >= src.size() || src[pos] != ',') { set_err("tableau de dossier tronqué"); depth--; return nullptr; }
                pos++;
                Node *c = parse_entry(n);
                if (!c) { depth--; return nullptr; }
                kids.push_back(c);
                total += c->size;
                if (c->is_dir) {
                    files += c->file_count;
                    dirs += 1 + c->dir_count;
                    if (c->incomplete()) n->flags |= FLAG_PARTIAL;
                } else {
                    files++;
                }
            }
            if (!kids.empty()) {
                Node **ak = static_cast<Node **>(arena->alloc(kids.size() * sizeof(Node *), alignof(Node *)));
                std::memcpy(ak, kids.data(), kids.size() * sizeof(Node *));
                n->children = ak;
                n->children_len = static_cast<uint32_t>(kids.size());
            }
            n->size = total;
            n->own_size = own;
            n->file_count = static_cast<int32_t>(files);
            n->dir_count = static_cast<int32_t>(dirs);
            depth--;
            return n;
        }
        set_err("entrée JSON invalide");
        depth--;
        return nullptr;
    }
};

} // namespace

int read_ncdu(FILE *in, ScanResult &out_res, NcduMeta &out_meta, std::string &err_out) {
    out_res = ScanResult{};
    out_meta = NcduMeta{};

    std::string raw;
    char chunk[16384];
    for (;;) {
        size_t n = std::fread(chunk, 1, sizeof(chunk), in);
        if (n > 0) raw.append(chunk, n);
        if (n < sizeof(chunk)) {
            if (std::ferror(in)) { err_out = "import ncdu : erreur de lecture"; return -1; }
            break;
        }
    }
    if (raw.empty()) { err_out = "import ncdu : fichier vide"; return -1; }

    JsonParser p{raw, 0, &out_res.arena, &err_out, false, 0};
    int64_t major = 0, minor = 0;
    if (!p.expect('[') || !p.parse_i64(major) || !p.expect(',') ||
        !p.parse_i64(minor) || !p.expect(',') || !p.expect('{')) {
        return -1;
    }
    if (major != 1) {
        err_out = "import ncdu : version non supportée";
        return -1;
    }
    p.skip_ws();
    if (p.pos < p.src.size() && p.src[p.pos] == '}') {
        p.pos++;
    } else {
        std::string key, val;
        for (;;) {
            if (!p.parse_string(key) || !p.expect(':')) return -1;
            if (key == "progname") { if (!p.parse_string(out_meta.progname)) return -1; }
            else if (key == "progver") { if (!p.parse_string(out_meta.progver)) return -1; }
            else if (key == "timestamp") { if (!p.parse_i64(out_meta.timestamp)) return -1; }
            else if (key == "de_host") { if (!p.parse_string(out_meta.host)) return -1; }
            else if (key == "de_fs_total") { if (!p.parse_i64(out_meta.fs_total)) return -1; }
            else if (key == "de_fs_used") { if (!p.parse_i64(out_meta.fs_used)) return -1; }
            else if (key == "de_fs_avail") { if (!p.parse_i64(out_meta.fs_avail)) return -1; }
            else { if (!p.skip_value()) return -1; }
            p.skip_ws();
            if (p.pos < p.src.size() && p.src[p.pos] == ',') { p.pos++; continue; }
            if (p.pos < p.src.size() && p.src[p.pos] == '}') { p.pos++; break; }
            p.set_err("métadonnées tronquées");
            return -1;
        }
    }
    if (!p.expect(',')) return -1;
    Node *root = p.parse_entry(nullptr);
    if (!root || !p.expect(']')) return -1;
    p.skip_ws();
    if (p.pos != p.src.size()) {
        p.set_err("données superflues après le tableau JSON");
        return -1;
    }
    out_res.root = root;
    int64_t since = (out_meta.timestamp > 0 ? out_meta.timestamp : static_cast<int64_t>(std::time(nullptr))) - RECENT_WINDOW_SEC;
    analyze_imported_tree(out_res, since, 32);
    return 0;
}

/* ── Prometheus Write ─────────────────────────────────────────────────────── */

int write_prom(FILE *out, const Node *root, int max_depth, int64_t min_bytes,
               std::string_view host, int64_t timestamp) {
    if (!root) return -1;
    if (max_depth <= 0) max_depth = 2;
    if (min_bytes < 0) min_bytes = 0;
    else if (min_bytes == 0) min_bytes = 100LL << 20;
    if (timestamp == 0) timestamp = static_cast<int64_t>(std::time(nullptr));

    std::string const_labels;
    if (!host.empty()) {
        const_labels = "host=\"";
        append_prom_label(const_labels, host);
        const_labels.push_back('"');
    }

    struct PromDir { const Node *n; std::string labels; };
    std::vector<PromDir> items;
    std::unordered_set<std::string> seen;

    auto walk = [&](auto &&self, const Node *n, int depth) -> void {
        if (depth > 0 && n->size < min_bytes) return;
        std::string lbl = "{";
        if (!const_labels.empty()) { lbl += const_labels; lbl.push_back(','); }
        lbl += "path=\"";
        append_prom_label(lbl, node_path_str(n));
        lbl += "\"}";
        if (seen.insert(lbl).second) {
            items.push_back({n, std::move(lbl)});
        }
        if (depth >= max_depth || n->children_len == 0) return;
        std::vector<const Node *> subdirs;
        for (uint32_t i = 0; i < n->children_len; i++) {
            if (n->children[i]->is_dir) subdirs.push_back(n->children[i]);
        }
        std::sort(subdirs.begin(), subdirs.end(), [](const Node *a, const Node *b) {
            return a->name_view() < b->name_view();
        });
        for (const Node *s : subdirs) self(self, s, depth + 1);
    };
    walk(walk, root, 0);

    std::fprintf(out, "# HELP disk_explorer_directory_bytes Disk usage of a directory, du-style (bytes).\n");
    std::fprintf(out, "# TYPE disk_explorer_directory_bytes gauge\n");
    for (const auto &d : items) std::fprintf(out, "disk_explorer_directory_bytes%s %lld\n", d.labels.c_str(), (long long)d.n->size);

    std::fprintf(out, "# HELP disk_explorer_directory_files Number of files below a directory.\n");
    std::fprintf(out, "# TYPE disk_explorer_directory_files gauge\n");
    for (const auto &d : items) std::fprintf(out, "disk_explorer_directory_files%s %d\n", d.labels.c_str(), d.n->file_count);

    std::fprintf(out, "# HELP disk_explorer_directory_incomplete 1 if part of the directory could not be read.\n");
    std::fprintf(out, "# TYPE disk_explorer_directory_incomplete gauge\n");
    for (const auto &d : items) std::fprintf(out, "disk_explorer_directory_incomplete%s %d\n", d.labels.c_str(), d.n->incomplete() ? 1 : 0);

    std::fprintf(out, "# HELP disk_explorer_scan_timestamp_seconds Unix time when the scan finished.\n");
    std::fprintf(out, "# TYPE disk_explorer_scan_timestamp_seconds gauge\n");
    if (!const_labels.empty()) std::fprintf(out, "disk_explorer_scan_timestamp_seconds{%s} %lld\n", const_labels.c_str(), (long long)timestamp);
    else std::fprintf(out, "disk_explorer_scan_timestamp_seconds %lld\n", (long long)timestamp);

    return std::ferror(out) ? -1 : 0;
}

} // namespace de
