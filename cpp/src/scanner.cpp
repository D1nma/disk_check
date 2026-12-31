#include "common.hpp"

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <condition_variable>
#include <cstring>
#include <deque>
#include <dirent.h>
#include <fcntl.h>
#include <mutex>
#include <sys/resource.h>
#include <sys/stat.h>
#include <thread>
#include <vector>

#ifdef __linux__
#include <sys/statfs.h>
#include <sys/syscall.h>
#endif

namespace de {

namespace {

inline int64_t stat_mtime_sec(const struct stat &st) noexcept {
#if defined(__APPLE__)
    return static_cast<int64_t>(st.st_mtimespec.tv_sec);
#else
    return static_cast<int64_t>(st.st_mtim.tv_sec);
#endif
}

inline int64_t stat_block_bytes(const struct stat &st) noexcept {
    return static_cast<int64_t>(st.st_blocks) * 512;
}

#ifdef __linux__
bool is_kern_fs(int64_t fs_type) noexcept {
    switch (fs_type) {
    case 0x9fa0: case 0x62656572: case 0x73636673: case 0x27e0eb:
    case 0x63677270: case 0x64626720: case 0x74726163: case 0x6165676c: case 0x1cd1:
        return true;
    default:
        return false;
    }
}
#else
bool is_kern_fs(int64_t) noexcept { return false; }
#endif

bool is_excluded(std::string_view path, const std::vector<std::string> &excludes) noexcept {
    for (const auto &ex : excludes) {
        if (ex.empty()) continue;
        if (ex == "/") return true;
        if (path == ex) return true;
        if (path.size() > ex.size() && path[ex.size()] == '/' && path.compare(0, ex.size(), ex) == 0) {
            return true;
        }
    }
    return false;
}

struct LinkRef {
    Node *node;
    uint64_t dev;
    uint64_t ino;
    uint64_t nlink;
};

struct DirTask {
    int dir_fd = -1;
    Node *node = nullptr;
    uint64_t parent_dev = 0;
    int64_t parent_fs = 0;
    bool is_root = false;
    int depth = 0;
};

struct WalkEntry {
    const char *name;
    uint32_t name_len;
    int64_t size;
    int64_t mod_time;
    uint64_t dev;
    uint64_t ino;
    uint64_t nlink;
    bool is_dir;
};

struct Worker {
    BumpArena arena;
    std::vector<unsigned char> dirent_buf;
    std::vector<WalkEntry> ents;
    std::vector<LinkRef> links;
    std::vector<ScanError> errs;
    std::string tmp_path;

    void add_error(const Node *n, std::string_view msg) {
        if (errs.size() >= MAX_ERRORS) return;
        tmp_path.clear();
        append_node_path(tmp_path, n);
        errs.push_back(ScanError{tmp_path, std::string(msg)});
    }
};

struct ScanPool {
    const ScanOptions *opts = nullptr;
    uint64_t root_dev = 0;
    int max_inline_depth = 16;
    int fd_budget = 256;
    int n_workers = 1;
    std::atomic<int> open_fds{0};
    std::atomic<int64_t> error_count{0};

    std::mutex mu;
    std::condition_variable cv;
    std::deque<DirTask> queue;
    size_t q_cap = 32;
    size_t pending_tasks = 0;
    bool done = false;
    std::string root_err;

    std::vector<Worker> workers;

    bool try_push(DirTask t) {
        std::lock_guard<std::mutex> lk(mu);
        if (queue.size() >= q_cap) return false;
        queue.push_back(t);
        pending_tasks++;
        cv.notify_one();
        return true;
    }

    void task_done() {
        std::lock_guard<std::mutex> lk(mu);
        pending_tasks--;
        if (pending_tasks == 0) {
            done = true;
            cv.notify_all();
        }
    }

    bool pop(DirTask &out) {
        std::unique_lock<std::mutex> lk(mu);
        cv.wait(lk, [&] { return !queue.empty() || done; });
        if (queue.empty()) return false;
        out = queue.front();
        queue.pop_front();
        return true;
    }
};

struct DirInfo {
    int64_t size = 0;
    int64_t fs_type = 0;
    uint64_t dev = 0;
    int stat_errs = 0;
    int first_stat_err = 0;
};

int list_dir_fd(Worker &w, int fd, bool is_root, uint64_t parent_dev, int64_t parent_fs, DirInfo &info) {
    info = {};
    w.ents.clear();

    struct stat st;
    if (::fstat(fd, &st) != 0) return errno;
    info.size = stat_block_bytes(st);
    info.dev = static_cast<uint64_t>(st.st_dev);

#ifdef __linux__
    if (is_root || info.dev != parent_dev || parent_fs == 0) {
        struct statfs stfs;
        if (::fstatfs(fd, &stfs) == 0) info.fs_type = static_cast<int64_t>(stfs.f_type);
        else info.fs_type = parent_fs;
    } else {
        info.fs_type = parent_fs;
    }
    if (!is_root && info.fs_type != 0 && is_kern_fs(info.fs_type)) return 0;

    if (w.dirent_buf.empty()) w.dirent_buf.resize(16u * 1024u);

    for (;;) {
        long nread = ::syscall(SYS_getdents64, fd, w.dirent_buf.data(), w.dirent_buf.size());
        if (nread < 0) {
            if (errno == EINTR) continue;
            return errno;
        }
        if (nread == 0) break;

        size_t off = 0, limit = static_cast<size_t>(nread);
        while (off + 19 < limit) {
            uint16_t reclen = 0;
            std::memcpy(&reclen, w.dirent_buf.data() + off + 16, sizeof(reclen));
            if (reclen < 20 || off + reclen > limit) break;

            const char *name = reinterpret_cast<const char *>(w.dirent_buf.data() + off + 19);
            size_t max_name = reclen - 19;
            size_t name_len = ::strnlen(name, max_name);
            off += reclen;

            if (name_len == 0) continue;
            if (name[0] == '.' && (name_len == 1 || (name_len == 2 && name[1] == '.'))) continue;

            struct stat cst;
            if (::fstatat(fd, name, &cst, AT_SYMLINK_NOFOLLOW) != 0) {
                if (errno != ENOENT) {
                    info.stat_errs++;
                    if (info.first_stat_err == 0) info.first_stat_err = errno;
                }
                continue;
            }
            bool is_dir = S_ISDIR(cst.st_mode);
            const char *nc = w.arena.strdup_view({name, name_len});
            w.ents.push_back(WalkEntry{
                nc, static_cast<uint32_t>(name_len),
                is_dir ? 0 : stat_block_bytes(cst),
                stat_mtime_sec(cst),
                static_cast<uint64_t>(cst.st_dev),
                static_cast<uint64_t>(cst.st_ino),
                static_cast<uint64_t>(cst.st_nlink),
                is_dir,
            });
        }
        if (w.dirent_buf.size() < 128u * 1024u && limit >= w.dirent_buf.size() / 2) {
            w.dirent_buf.resize(128u * 1024u);
        }
    }
    return 0;
#else
    (void)parent_dev;
    info.fs_type = parent_fs;
    int dup_fd = ::dup(fd);
    if (dup_fd < 0) return errno;
    DIR *dir = ::fdopendir(dup_fd);
    if (!dir) { int e = errno; ::close(dup_fd); return e; }
    for (;;) {
        errno = 0;
        struct dirent *de = ::readdir(dir);
        if (!de) {
            int e = errno;
            ::closedir(dir);
            if (e != 0) return e;
            break;
        }
        std::string_view nv(de->d_name);
        if (nv.empty() || nv == "." || nv == "..") continue;
        struct stat cst;
        if (::fstatat(fd, de->d_name, &cst, AT_SYMLINK_NOFOLLOW) != 0) {
            if (errno != ENOENT) {
                info.stat_errs++;
                if (info.first_stat_err == 0) info.first_stat_err = errno;
            }
            continue;
        }
        bool is_dir = S_ISDIR(cst.st_mode);
        const char *nc = w.arena.strdup_view(nv);
        w.ents.push_back(WalkEntry{
            nc, static_cast<uint32_t>(nv.size()),
            is_dir ? 0 : stat_block_bytes(cst),
            stat_mtime_sec(cst),
            static_cast<uint64_t>(cst.st_dev),
            static_cast<uint64_t>(cst.st_ino),
            static_cast<uint64_t>(cst.st_nlink),
            is_dir,
        });
    }
    return 0;
#endif
}

void record_dir_open_error(ScanPool &pool, Worker &w, Node *node, bool is_root, int errnum) {
    if (is_root) {
        w.tmp_path.clear();
        append_node_path(w.tmp_path, node);
        std::lock_guard<std::mutex> lk(pool.mu);
        if (pool.root_err.empty()) {
            pool.root_err = w.tmp_path + " : " + describe_errno(errnum);
        }
        return;
    }
    node->flags |= FLAG_UNREADABLE;
    pool.error_count.fetch_add(1, std::memory_order_relaxed);
    w.add_error(node, describe_errno(errnum));
}

void process_dir(ScanPool &pool, Worker &w, DirTask task) {
    UniqueFd fd(task.dir_fd);
    if (!fd) {
        w.tmp_path.clear();
        append_node_path(w.tmp_path, task.node);
        int flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
        if (!task.is_root) flags |= O_NOFOLLOW;
        int raw = ::open(w.tmp_path.c_str(), flags);
        if (raw < 0) {
            record_dir_open_error(pool, w, task.node, task.is_root, errno);
            return;
        }
        fd.reset(raw);
        pool.open_fds.fetch_add(1, std::memory_order_relaxed);
    }

    auto close_fd = [&]() {
        if (fd) {
            fd.reset();
            pool.open_fds.fetch_sub(1, std::memory_order_relaxed);
        }
    };

    DirInfo info;
    int list_err = list_dir_fd(w, fd.get(), task.is_root, task.parent_dev, task.parent_fs, info);
    if (list_err != 0) {
        close_fd();
        record_dir_open_error(pool, w, task.node, task.is_root, list_err);
        return;
    }
    if (!task.is_root && is_kern_fs(info.fs_type)) {
        close_fd();
        return;
    }
    if (!task.is_root && info.dev != task.parent_dev) {
        task.node->flags |= FLAG_MOUNT_ROOT;
    }
    if (info.stat_errs > 0) {
        task.node->flags |= FLAG_UNREADABLE;
        pool.error_count.fetch_add(1, std::memory_order_relaxed);
        char msg[256];
        std::snprintf(msg, sizeof(msg), "%d entrée(s) illisible(s) : %s",
                      info.stat_errs, describe_errno(info.first_stat_err));
        w.add_error(task.node, msg);
    }

    task.node->size = info.size;
    task.node->own_size = info.size;

    if (w.ents.empty()) {
        close_fd();
        return;
    }

    size_t ent_count = w.ents.size();
    Node **children = static_cast<Node **>(w.arena.alloc(ent_count * sizeof(Node *), alignof(Node *)));
    size_t child_count = 0;
    bool has_excludes = !pool.opts->excludes.empty();

    std::vector<Node *> leftover;
    for (size_t i = 0; i < ent_count; i++) {
        const WalkEntry &e = w.ents[i];
        if (pool.opts->same_device && pool.root_dev != 0 && e.dev != pool.root_dev) continue;

        Node *child = static_cast<Node *>(w.arena.alloc(sizeof(Node), alignof(Node)));
        new (child) Node{};
        child->name = e.name;
        child->name_len = e.name_len;
        child->mod_time = e.mod_time;
        child->is_dir = e.is_dir;
        child->parent = task.node;

        if (has_excludes) {
            w.tmp_path.clear();
            append_node_path(w.tmp_path, child);
            if (is_excluded(w.tmp_path, pool.opts->excludes)) continue;
        }

        if (!e.is_dir) {
            child->size = e.size;
            child->file_count = 1;
            if (e.nlink > 1) {
                child->flags |= FLAG_HARDLINK;
                w.links.push_back(LinkRef{child, e.dev, e.ino, e.nlink});
            }
        } else {
            bool dispatched = false;
            if (pool.n_workers > 1) {
                DirTask ct{-1, child, info.dev, info.fs_type, false, task.depth + 1};
                dispatched = pool.try_push(ct);
            }
            if (!dispatched) leftover.push_back(child);
        }
        children[child_count++] = child;
    }

    task.node->children = children;
    task.node->children_len = static_cast<uint32_t>(child_count);

    bool keep_fd = (!leftover.empty() && task.depth < pool.max_inline_depth &&
                    pool.open_fds.load(std::memory_order_relaxed) < pool.fd_budget);
    if (!keep_fd) close_fd();

    for (Node *sub : leftover) {
        int cfd = -1;
        if (fd) {
            cfd = ::openat(fd.get(), sub->name, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
            if (cfd >= 0) {
                pool.open_fds.fetch_add(1, std::memory_order_relaxed);
            } else if (errno != EMFILE && errno != ENFILE) {
                record_dir_open_error(pool, w, sub, false, errno);
                continue;
            }
        }
        DirTask ct{cfd, sub, info.dev, info.fs_type, false, task.depth + 1};
        process_dir(pool, w, ct);
    }
    close_fd();
}

/* ── Hardlinks & aggregation ──────────────────────────────────────────────── */

Node *lowest_common_ancestor(Node *a, Node *b) noexcept {
    size_t da = 0, db = 0;
    for (Node *p = a; p; p = p->parent) da++;
    for (Node *p = b; p; p = p->parent) db++;
    while (da > db) { a = a->parent; da--; }
    while (db > da) { b = b->parent; db--; }
    while (a && b && a != b) { a = a->parent; b = b->parent; }
    return a;
}

void attribute_hardlinks(std::vector<LinkRef> &links) {
    if (links.empty()) return;
    std::sort(links.begin(), links.end(), [](const LinkRef &a, const LinkRef &b) {
        if (a.dev != b.dev) return a.dev < b.dev;
        return a.ino < b.ino;
    });
    for (size_t start = 0; start < links.size();) {
        size_t end = start + 1;
        while (end < links.size() && links[end].dev == links[start].dev && links[end].ino == links[start].ino) {
            end++;
        }
        Node *canon = links[start].node;
        for (size_t i = start + 1; i < end; i++) {
            if (compare_node_paths(links[i].node, canon) < 0) canon = links[i].node;
        }
        int64_t sz = canon->size;
        for (size_t i = start; i < end; i++) {
            if (links[i].node != canon) links[i].node->size = 0;
        }
        if (sz > 0) {
            Node *stop = nullptr;
            if (static_cast<uint64_t>(end - start) >= links[start].nlink) {
                stop = canon;
                for (size_t i = start; i < end; i++) stop = lowest_common_ancestor(stop, links[i].node);
            }
            for (Node *p = canon; p && p != stop; p = p->parent) p->pinned_bytes += sz;
        }
        start = end;
    }
}

/* Exact Go container/heap tie-breaking */
struct FileHeap {
    std::vector<Node *> data;
    size_t cap = 0;

    void sift_up(size_t idx) {
        while (idx > 0) {
            size_t parent = (idx - 1) / 2;
            if (data[parent]->size <= data[idx]->size) break;
            std::swap(data[parent], data[idx]);
            idx = parent;
        }
    }
    void sift_down(size_t idx) {
        size_t n = data.size();
        for (;;) {
            size_t left = 2 * idx + 1, right = left + 1, smallest = idx;
            if (left < n && data[left]->size < data[smallest]->size) smallest = left;
            if (right < n && data[right]->size < data[smallest]->size) smallest = right;
            if (smallest == idx) break;
            std::swap(data[idx], data[smallest]);
            idx = smallest;
        }
    }
    void consider(Node *n) {
        if (cap == 0 || n->size <= 0) return;
        if (data.size() < cap) {
            data.push_back(n);
            sift_up(data.size() - 1);
        } else if (data[0]->size < n->size) {
            data[0] = data.back();
            data.pop_back();
            if (!data.empty()) sift_down(0);
            data.push_back(n);
            sift_up(data.size() - 1);
        }
    }
    std::vector<Node *> extract_desc() {
        std::vector<Node *> out(data.size());
        for (size_t i = out.size(); i > 0; i--) {
            out[i - 1] = data[0];
            data[0] = data.back();
            data.pop_back();
            if (!data.empty()) sift_down(0);
        }
        return out;
    }
};

int64_t aggregate_rec(Node *n, int64_t recent_since, FileHeap &top_h) {
    if (!n->is_dir) {
        if (n->size > 0) {
            top_h.consider(n);
            if (n->mod_time >= recent_since) return n->size;
        }
        return 0;
    }
    int64_t own = n->size, files = 0, dirs = 0, sz = 0, rec = 0;
    for (uint32_t i = 0; i < n->children_len; i++) {
        Node *c = n->children[i];
        rec += aggregate_rec(c, recent_since, top_h);
        sz += c->size;
        if (c->is_dir) {
            files += c->file_count;
            dirs += 1 + c->dir_count;
            if (c->incomplete()) n->flags |= FLAG_PARTIAL;
        } else {
            files++;
        }
    }
    n->size = own + sz;
    n->file_count = static_cast<int32_t>(files);
    n->dir_count = static_cast<int32_t>(dirs);
    n->recent_bytes = rec;
    return rec;
}

void collect_top_rec(const Node *n, FileHeap &h) {
    if (!n) return;
    if (!n->is_dir) { h.consider(const_cast<Node *>(n)); return; }
    for (uint32_t i = 0; i < n->children_len; i++) collect_top_rec(n->children[i], h);
}

int64_t analyze_rec(Node *n, int64_t recent_since, FileHeap &top_h, ScanResult &res, std::string &pbuf) {
    if (!n->is_dir) {
        if (n->size > 0) {
            top_h.consider(n);
            if (n->mod_time >= recent_since) return n->size;
        }
        return 0;
    }
    if (n->flags & FLAG_UNREADABLE) {
        res.error_count++;
        if (res.errors.size() < MAX_ERRORS) {
            pbuf.clear();
            append_node_path(pbuf, n);
            res.errors.push_back(ScanError{pbuf, "illisible lors du scan"});
        }
    }
    int64_t rec = 0;
    for (uint32_t i = 0; i < n->children_len; i++) {
        rec += analyze_rec(n->children[i], recent_since, top_h, res, pbuf);
    }
    n->recent_bytes = rec;
    return rec;
}

int select_workers(int requested, int &out_fd_budget) {
    unsigned ncpu = std::thread::hardware_concurrency();
    if (ncpu < 1) ncpu = 1;
    int target = requested > 0 ? requested : static_cast<int>(ncpu * 2);
    if (target > 64) target = 64;
    if (target < 1) target = 1;

    int fd_budget = 256;
    struct rlimit rl;
    if (::getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY) {
        if (rl.rlim_cur > 48) {
            uint64_t avail = static_cast<uint64_t>(rl.rlim_cur) - 32;
            fd_budget = avail > 512 ? 512 : static_cast<int>(avail);
        } else {
            fd_budget = 8;
        }
    }
    if (target > fd_budget / 2 && fd_budget >= 2) target = fd_budget / 2;
    if (target < 1) target = 1;
    out_fd_budget = fd_budget;
    return target;
}

} // namespace

std::vector<Node *> collect_top_files(const Node *root, size_t limit) {
    if (!root || limit == 0) return {};
    FileHeap h;
    h.cap = limit;
    h.data.reserve(limit);
    collect_top_rec(root, h);
    return h.extract_desc();
}

void analyze_imported_tree(ScanResult &res, int64_t recent_since, size_t top_n) {
    if (!res.root) return;
    res.recent_since = recent_since;
    FileHeap h;
    h.cap = top_n > 32 ? top_n : 32;
    h.data.reserve(h.cap);
    std::string pbuf;
    analyze_rec(res.root, recent_since, h, res, pbuf);
    res.top_files = h.extract_desc();
    std::sort(res.errors.begin(), res.errors.end(), [](const ScanError &a, const ScanError &b) {
        return a.path < b.path;
    });
}

ScanResult scan_local(const std::string &root_path, const ScanOptions &opts) {
    ScanResult res;
    std::string abs = resolve_abs_path(root_path);
    struct stat rst;
    if (::lstat(abs.c_str(), &rst) != 0) {
        res.fatal_err = abs + " : " + describe_errno(errno);
        return res;
    }

    Node *root = static_cast<Node *>(res.arena.alloc(sizeof(Node), alignof(Node)));
    new (root) Node{};
    root->name = res.arena.strdup_view(abs);
    root->name_len = static_cast<uint32_t>(abs.size());
    root->is_dir = S_ISDIR(rst.st_mode);
    root->mod_time = stat_mtime_sec(rst);

    if (!root->is_dir) {
        root->size = stat_block_bytes(rst);
        root->file_count = 1;
        res.root = root;
        return res;
    }

    int fd_budget = 256;
    int n_workers = select_workers(opts.workers, fd_budget);

    ScanPool pool;
    pool.opts = &opts;
    pool.root_dev = static_cast<uint64_t>(rst.st_dev);
    pool.fd_budget = fd_budget;
    pool.n_workers = n_workers;
    pool.max_inline_depth = std::clamp(fd_budget / (n_workers * 2), 4, 32);
    pool.q_cap = std::max<size_t>(static_cast<size_t>(n_workers) * 4, 16);
    pool.workers.resize(static_cast<size_t>(n_workers));

    DirTask root_task{-1, root, pool.root_dev, 0, true, 0};
    if (n_workers == 1) {
        process_dir(pool, pool.workers[0], root_task);
    } else {
        pool.queue.push_back(root_task);
        pool.pending_tasks = 1;
        std::vector<std::thread> threads;
        threads.reserve(static_cast<size_t>(n_workers));
        for (int i = 0; i < n_workers; i++) {
            threads.emplace_back([&pool, i] {
                DirTask t;
                while (pool.pop(t)) {
                    process_dir(pool, pool.workers[static_cast<size_t>(i)], t);
                    pool.task_done();
                }
            });
        }
        for (auto &th : threads) th.join();
    }

    for (auto &w : pool.workers) res.arena.merge_from(w.arena);

    if (!pool.root_err.empty()) {
        res.fatal_err = std::move(pool.root_err);
        return res;
    }

    std::vector<LinkRef> all_links;
    for (auto &w : pool.workers) {
        all_links.insert(all_links.end(), w.links.begin(), w.links.end());
        for (auto &e : w.errs) res.errors.push_back(std::move(e));
    }
    std::sort(res.errors.begin(), res.errors.end(), [](const ScanError &a, const ScanError &b) {
        return a.path < b.path;
    });
    if (res.errors.size() > MAX_ERRORS) res.errors.resize(MAX_ERRORS);

    attribute_hardlinks(all_links);

    int64_t recent_since = static_cast<int64_t>(std::time(nullptr)) - RECENT_WINDOW_SEC;
    FileHeap top_h;
    top_h.cap = 32;
    top_h.data.reserve(32);
    aggregate_rec(root, recent_since, top_h);

    res.root = root;
    res.top_files = top_h.extract_desc();
    res.error_count = pool.error_count.load();
    res.recent_since = recent_since;
    return res;
}

} // namespace de
