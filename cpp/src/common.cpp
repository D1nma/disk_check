#include "common.hpp"

#include <cerrno>
#include <climits>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/statvfs.h>

namespace de {

/* ── BumpArena ────────────────────────────────────────────────────────────── */

static constexpr size_t ARENA_CHUNK_SIZE = 64u * 1024u;

void *BumpArena::alloc(size_t size, size_t align) {
    if (align < 1) align = 1;
    if (!chunks_.empty()) {
        Chunk &c = chunks_.back();
        size_t off = (c.used + align - 1) & ~(align - 1);
        if (off <= c.cap && size <= c.cap - off) {
            c.used = off + size;
            return c.mem.get() + off;
        }
    }
    size_t cap = ARENA_CHUNK_SIZE;
    if (size + align > cap) cap = size + align;
    Chunk nc;
    nc.mem = std::make_unique<std::byte[]>(cap);
    nc.cap = cap;
    size_t off = 0;
    nc.used = off + size;
    void *ptr = nc.mem.get() + off;
    chunks_.push_back(std::move(nc));
    return ptr;
}

const char *BumpArena::strdup_view(std::string_view sv) {
    char *p = static_cast<char *>(alloc(sv.size() + 1, 1));
    if (!sv.empty()) std::memcpy(p, sv.data(), sv.size());
    p[sv.size()] = '\0';
    return p;
}

void BumpArena::merge_from(BumpArena &other) {
    chunks_.reserve(chunks_.size() + other.chunks_.size());
    for (auto &c : other.chunks_) {
        chunks_.push_back(std::move(c));
    }
    other.chunks_.clear();
}

/* ── UTF-8 decoding & sanitization ────────────────────────────────────────── */

static uint32_t decode_utf8(const unsigned char *s, size_t n, size_t &out_len) noexcept {
    unsigned char c0 = s[0];
    if (c0 < 0x80) { out_len = 1; return c0; }
    if ((c0 & 0xE0) == 0xC0) {
        if (n >= 2 && (s[1] & 0xC0) == 0x80) {
            uint32_t cp = ((uint32_t)(c0 & 0x1F) << 6) | (uint32_t)(s[1] & 0x3F);
            if (cp >= 0x80) { out_len = 2; return cp; }
        }
        out_len = 1; return 0xFFFD;
    }
    if ((c0 & 0xF0) == 0xE0) {
        if (n >= 3 && (s[1] & 0xC0) == 0x80 && (s[2] & 0xC0) == 0x80) {
            uint32_t cp = ((uint32_t)(c0 & 0x0F) << 12) |
                          ((uint32_t)(s[1] & 0x3F) << 6) |
                          (uint32_t)(s[2] & 0x3F);
            if (cp >= 0x800 && !(cp >= 0xD800 && cp <= 0xDFFF)) { out_len = 3; return cp; }
        }
        out_len = 1; return 0xFFFD;
    }
    if ((c0 & 0xF8) == 0xF0) {
        if (n >= 4 && (s[1] & 0xC0) == 0x80 && (s[2] & 0xC0) == 0x80 && (s[3] & 0xC0) == 0x80) {
            uint32_t cp = ((uint32_t)(c0 & 0x07) << 18) |
                          ((uint32_t)(s[1] & 0x3F) << 12) |
                          ((uint32_t)(s[2] & 0x3F) << 6) |
                          (uint32_t)(s[3] & 0x3F);
            if (cp >= 0x10000 && cp <= 0x10FFFF) { out_len = 4; return cp; }
        }
        out_len = 1; return 0xFFFD;
    }
    out_len = 1; return 0xFFFD;
}

static bool is_unsafe_rune(uint32_t r) noexcept {
    if (r >= 0x80 && r <= 0x9F) return true;
    if (r >= 0x202A && r <= 0x202E) return true;
    if (r >= 0x2066 && r <= 0x2069) return true;
    if (r == 0x200E || r == 0x200F || r == 0x061C) return true;
    return false;
}

void append_textsafe(std::string &out, std::string_view s) {
    const auto *u = reinterpret_cast<const unsigned char *>(s.data());
    size_t i = 0, n = s.size();
    while (i < n) {
        unsigned char c = u[i];
        if (c < 0x80) {
            if (c == '\n') out.append("\\n", 2);
            else if (c == '\r') out.append("\\r", 2);
            else if (c == '\t') out.append("\\t", 2);
            else if (c < 0x20 || c == 0x7F) out.push_back('?');
            else out.push_back(static_cast<char>(c));
            i++;
        } else {
            size_t clen = 0;
            uint32_t cp = decode_utf8(u + i, n - i, clen);
            if (cp == 0xFFFD && clen == 1) out.append("\xEF\xBF\xBD", 3);
            else if (is_unsafe_rune(cp)) out.push_back('?');
            else out.append(s.data() + i, clen);
            i += clen;
        }
    }
}

static constexpr char HEX_DIGITS[17] = "0123456789abcdef";

void append_json_str(std::string &out, std::string_view s) {
    out.push_back('"');
    const auto *u = reinterpret_cast<const unsigned char *>(s.data());
    size_t i = 0, n = s.size();
    while (i < n) {
        unsigned char c = u[i];
        if (c >= 0x20 && c < 0x7F && c != '"' && c != '\\') {
            size_t start = i++;
            while (i < n && u[i] >= 0x20 && u[i] < 0x7F && u[i] != '"' && u[i] != '\\') i++;
            out.append(s.data() + start, i - start);
            continue;
        }
        if (c >= 0x80) {
            size_t clen = 0;
            uint32_t cp = decode_utf8(u + i, n - i, clen);
            if (cp == 0xFFFD && clen == 1) out.append("\xEF\xBF\xBD", 3);
            else out.append(s.data() + i, clen);
            i += clen;
            continue;
        }
        switch (c) {
        case '"':  out.append("\\\"", 2); break;
        case '\\': out.append("\\\\", 2); break;
        case '\n': out.append("\\n", 2); break;
        case '\r': out.append("\\r", 2); break;
        case '\t': out.append("\\t", 2); break;
        default: {
            char esc[6] = {'\\', 'u', '0', '0', HEX_DIGITS[c >> 4], HEX_DIGITS[c & 0xF]};
            out.append(esc, 6);
            break;
        }
        }
        i++;
    }
    out.push_back('"');
}

void append_prom_label(std::string &out, std::string_view s) {
    const auto *u = reinterpret_cast<const unsigned char *>(s.data());
    size_t i = 0, n = s.size();
    while (i < n) {
        unsigned char c = u[i];
        if (c == '\\') { out.append("\\\\", 2); i++; }
        else if (c == '"') { out.append("\\\"", 2); i++; }
        else if (c == '\n') { out.append("\\n", 2); i++; }
        else if (c < 0x80) { out.push_back(static_cast<char>(c)); i++; }
        else {
            size_t clen = 0;
            uint32_t cp = decode_utf8(u + i, n - i, clen);
            if (cp == 0xFFFD && clen == 1) out.append("\xEF\xBF\xBD", 3);
            else out.append(s.data() + i, clen);
            i += clen;
        }
    }
}

void append_size(std::string &out, int64_t size) {
    static constexpr const char *units[5] = {"B", "KiB", "MiB", "GiB", "TiB"};
    double f = static_cast<double>(size);
    int idx = 0;
    while (f >= 1024.0 && idx < 4) {
        f /= 1024.0;
        idx++;
    }
    char buf[32];
    int n = std::snprintf(buf, sizeof(buf), "%.1f %s", f, units[idx]);
    if (n > 0) out.append(buf, static_cast<size_t>(n));
}

void append_node_path(std::string &out, const Node *n) {
    if (!n) return;
    if (!n->parent) {
        out.append(n->name, n->name_len);
        return;
    }
    const Node *stack_buf[64];
    std::vector<const Node *> heap_buf;
    size_t depth = 0;
    for (const Node *p = n; p; p = p->parent) depth++;
    const Node **chain = stack_buf;
    if (depth > 64) {
        heap_buf.resize(depth);
        chain = heap_buf.data();
    }
    size_t idx = depth;
    for (const Node *p = n; p; p = p->parent) chain[--idx] = p;
    out.append(chain[0]->name, chain[0]->name_len);
    bool root_is_slash = (chain[0]->name_len == 1 && chain[0]->name[0] == '/');
    for (size_t i = 1; i < depth; i++) {
        if (!(i == 1 && root_is_slash)) out.push_back('/');
        out.append(chain[i]->name, chain[i]->name_len);
    }
}

std::string node_path_str(const Node *n) {
    std::string s;
    s.reserve(128);
    append_node_path(s, n);
    return s;
}

int compare_node_paths(const Node *a, const Node *b) {
    if (a == b) return 0;
    const Node *sa[64], *sb[64];
    std::vector<const Node *> ha, hb;
    size_t da = 0, db = 0;
    for (const Node *p = a; p; p = p->parent) da++;
    for (const Node *p = b; p; p = p->parent) db++;
    const Node **ca = sa, **cb = sb;
    if (da > 64) { ha.resize(da); ca = ha.data(); }
    if (db > 64) { hb.resize(db); cb = hb.data(); }
    size_t i = da;
    for (const Node *p = a; p; p = p->parent) ca[--i] = p;
    i = db;
    for (const Node *p = b; p; p = p->parent) cb[--i] = p;

    size_t min_d = da < db ? da : db;
    for (size_t k = 0; k < min_d; k++) {
        if (ca[k] == cb[k]) continue;
        int r = ca[k]->name_view().compare(cb[k]->name_view());
        if (r != 0) return r;
    }
    if (da != db) return da < db ? -1 : 1;
    return 0;
}

const char *describe_errno(int errnum) {
    switch (errnum) {
    case EACCES:
    case EPERM:   return "permission refusée";
    case ENOENT:  return "introuvable";
    case EIO:     return "erreur d'entrée/sortie";
    case ELOOP:   return "trop de liens symboliques";
    case ENOTDIR: return "pas un dossier";
    case ESTALE:  return "handle NFS périmé";
    default:      return std::strerror(errnum);
    }
}

std::string resolve_abs_path(std::string_view path) {
    if (path.empty()) path = ".";
    std::string raw;
    if (path.front() == '/') {
        raw.assign(path);
    } else {
        char cwd[PATH_MAX];
        if (::getcwd(cwd, sizeof(cwd))) {
            raw.assign(cwd);
            if (!raw.empty() && raw.back() != '/') raw.push_back('/');
            raw.append(path);
        } else {
            raw.assign(path);
        }
    }
    std::vector<std::string_view> parts;
    size_t i = 0, n = raw.size();
    while (i < n) {
        while (i < n && raw[i] == '/') i++;
        if (i >= n) break;
        size_t start = i;
        while (i < n && raw[i] != '/') i++;
        std::string_view seg(raw.data() + start, i - start);
        if (seg == ".") continue;
        if (seg == "..") {
            if (!parts.empty()) parts.pop_back();
            continue;
        }
        parts.push_back(seg);
    }
    if (parts.empty()) return "/";
    std::string out;
    out.reserve(raw.size() + 1);
    for (auto seg : parts) {
        out.push_back('/');
        out.append(seg);
    }
    return out;
}

DiskInfo get_disk_info(const std::string &path) {
    DiskInfo d;
    struct statvfs st;
    if (::statvfs(path.c_str(), &st) != 0) return d;
    uint64_t bsize = st.f_frsize ? static_cast<uint64_t>(st.f_frsize) : static_cast<uint64_t>(st.f_bsize);
    d.total = static_cast<int64_t>(static_cast<uint64_t>(st.f_blocks) * bsize);
    d.avail = static_cast<int64_t>(static_cast<uint64_t>(st.f_bavail) * bsize);
    uint64_t free_all = static_cast<uint64_t>(st.f_bfree) * bsize;
    if (static_cast<uint64_t>(d.total) >= free_all) {
        d.used = static_cast<int64_t>(static_cast<uint64_t>(d.total) - free_all);
    }
    return d;
}

int write_atomic_file(const std::string &path, WriteFn fn, void *ctx, bool exclusive, std::string &err_out) {
    std::string tmpl;
    auto slash = path.rfind('/');
    if (slash != std::string::npos) {
        tmpl.assign(path, 0, slash + 1);
        tmpl.push_back('.');
        tmpl.append(path, slash + 1);
    } else {
        tmpl = "." + path;
    }
    tmpl += ".XXXXXX";

    std::vector<char> tbuf(tmpl.begin(), tmpl.end());
    tbuf.push_back('\0');
    int fd = ::mkstemp(tbuf.data());
    if (fd < 0) {
        err_out = path + " : " + std::strerror(errno);
        return -1;
    }
    std::string tmp_path(tbuf.data());
    FILE *f = ::fdopen(fd, "wb");
    if (!f) {
        int e = errno;
        ::close(fd);
        ::unlink(tmp_path.c_str());
        err_out = path + " : " + std::strerror(e);
        return -1;
    }
    int rc = fn(f, ctx);
    if (rc != 0 || std::fflush(f) != 0 || std::ferror(f)) {
        int e = errno ? errno : EIO;
        std::fclose(f);
        ::unlink(tmp_path.c_str());
        if (err_out.empty()) err_out = path + " : " + std::strerror(e);
        return -1;
    }
    (void)::fchmod(::fileno(f), 0644);
    if (std::fclose(f) != 0) {
        int e = errno;
        ::unlink(tmp_path.c_str());
        err_out = path + " : " + std::strerror(e);
        return -1;
    }
    if (exclusive) {
        if (::link(tmp_path.c_str(), path.c_str()) != 0) {
            int e = errno;
            ::unlink(tmp_path.c_str());
            err_out = path + " : " + std::strerror(e);
            return e == EEXIST ? -2 : -1;
        }
        ::unlink(tmp_path.c_str());
    } else {
        if (::rename(tmp_path.c_str(), path.c_str()) != 0) {
            int e = errno;
            ::unlink(tmp_path.c_str());
            err_out = path + " : " + std::strerror(e);
            return -1;
        }
    }
    return 0;
}

} // namespace de
