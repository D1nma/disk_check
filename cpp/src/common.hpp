#pragma once

#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <ctime>
#include <memory>
#include <string>
#include <string_view>
#include <unistd.h>
#include <vector>

namespace de {

inline constexpr int EXIT_OK_CODE      = 0;
inline constexpr int EXIT_FATAL_CODE   = 1;
inline constexpr int EXIT_PARTIAL_CODE = 2;
inline constexpr int EXIT_USAGE_CODE   = 64;

inline constexpr uint16_t FLAG_UNREADABLE = 1u << 0;
inline constexpr uint16_t FLAG_PARTIAL    = 1u << 1;
inline constexpr uint16_t FLAG_HARDLINK   = 1u << 2;
inline constexpr uint16_t FLAG_MOUNT_ROOT = 1u << 3;

inline constexpr size_t MAX_ERRORS = 1000;
inline constexpr int64_t RECENT_WINDOW_SEC = 24 * 3600;

/* RAII POSIX file descriptor */
class UniqueFd {
public:
    UniqueFd() noexcept = default;
    explicit UniqueFd(int fd) noexcept : fd_(fd) {}
    ~UniqueFd() { reset(); }
    UniqueFd(const UniqueFd &) = delete;
    UniqueFd &operator=(const UniqueFd &) = delete;
    UniqueFd(UniqueFd &&o) noexcept : fd_(o.fd_) { o.fd_ = -1; }
    UniqueFd &operator=(UniqueFd &&o) noexcept {
        if (this != &o) { reset(); fd_ = o.fd_; o.fd_ = -1; }
        return *this;
    }
    int get() const noexcept { return fd_; }
    explicit operator bool() const noexcept { return fd_ >= 0; }
    int release() noexcept { int f = fd_; fd_ = -1; return f; }
    void reset(int nfd = -1) noexcept {
        if (fd_ >= 0) ::close(fd_);
        fd_ = nfd;
    }
private:
    int fd_ = -1;
};

/* Monotonic bump arena owned via RAII */
class BumpArena {
public:
    BumpArena() = default;
    BumpArena(BumpArena &&) noexcept = default;
    BumpArena &operator=(BumpArena &&) noexcept = default;
    BumpArena(const BumpArena &) = delete;
    BumpArena &operator=(const BumpArena &) = delete;

    void *alloc(size_t size, size_t align);
    const char *strdup_view(std::string_view sv);
    void merge_from(BumpArena &other);

private:
    struct Chunk {
        std::unique_ptr<std::byte[]> mem;
        size_t used = 0;
        size_t cap = 0;
    };
    std::vector<Chunk> chunks_;
};

struct Node {
    const char *name = nullptr;
    Node *parent = nullptr;
    Node **children = nullptr;
    int64_t size = 0;
    int64_t own_size = 0;
    int64_t mod_time = 0;
    int64_t pinned_bytes = 0;
    int64_t recent_bytes = 0;
    uint32_t name_len = 0;
    uint32_t children_len = 0;
    int32_t file_count = 0;
    int32_t dir_count = 0;
    uint16_t flags = 0;
    bool is_dir = false;

    std::string_view name_view() const noexcept { return {name ? name : "", name_len}; }
    bool incomplete() const noexcept { return (flags & (FLAG_UNREADABLE | FLAG_PARTIAL)) != 0; }
    int64_t freeable() const noexcept {
        int64_t f = size - pinned_bytes;
        return f < 0 ? 0 : f;
    }
};

struct ScanError {
    std::string path;
    std::string err;
};

struct DiskInfo {
    int64_t total = 0;
    int64_t used = 0;
    int64_t avail = 0;
};

struct NcduMeta {
    std::string progname;
    std::string progver;
    int64_t timestamp = 0;
    std::string host;
    int64_t fs_total = 0;
    int64_t fs_used = 0;
    int64_t fs_avail = 0;
};

struct ScanOptions {
    bool same_device = false;
    std::vector<std::string> excludes;
    int workers = 0;
};

struct ScanResult {
    Node *root = nullptr;
    std::vector<Node *> top_files;
    std::vector<ScanError> errors;
    int64_t error_count = 0;
    int64_t recent_since = 0;
    BumpArena arena;
    std::string fatal_err;
};

/* String, UTF-8, path, disk, and atomic file helpers */
void append_textsafe(std::string &out, std::string_view s);
void append_json_str(std::string &out, std::string_view s);
void append_prom_label(std::string &out, std::string_view s);
void append_size(std::string &out, int64_t size);
void append_node_path(std::string &out, const Node *n);
std::string node_path_str(const Node *n);
int compare_node_paths(const Node *a, const Node *b);
const char *describe_errno(int errnum);
std::string resolve_abs_path(std::string_view path);
DiskInfo get_disk_info(const std::string &path);

using WriteFn = int (*)(FILE *f, void *ctx);
int write_atomic_file(const std::string &path, WriteFn fn, void *ctx, bool exclusive, std::string &err_out);

/* Scanner */
ScanResult scan_local(const std::string &root_path, const ScanOptions &opts);
void analyze_imported_tree(ScanResult &res, int64_t recent_since, size_t top_n);
std::vector<Node *> collect_top_files(const Node *root, size_t limit);

/* Display */
void display_summary(FILE *out, const ScanResult &res, DiskInfo disk, int top_n, time_t now);
int display_summary_json(FILE *out, const ScanResult &res, DiskInfo disk, int top_n, time_t now);
void display_tree(FILE *out, const Node *root, int max_depth);

/* Export / Import */
int write_ncdu(FILE *out, const Node *root, const NcduMeta &meta);
int read_ncdu(FILE *in, ScanResult &out_res, NcduMeta &out_meta, std::string &err_out);
int write_prom(FILE *out, const Node *root, int max_depth, int64_t min_bytes,
               std::string_view host, int64_t timestamp);

} // namespace de
