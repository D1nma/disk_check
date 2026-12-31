#define _GNU_SOURCE
#include "common.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdalign.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#ifdef __linux__
#include <sys/statfs.h>
#include <sys/syscall.h>
#endif

/* ── Platform helpers ─────────────────────────────────────────────────────── */

static inline int64_t stat_mtime_sec(const struct stat *st) {
#if defined(__APPLE__)
    return (int64_t)st->st_mtimespec.tv_sec;
#else
    return (int64_t)st->st_mtim.tv_sec;
#endif
}

static inline int64_t stat_block_bytes(const struct stat *st) {
    return (int64_t)st->st_blocks * 512;
}

#ifdef __linux__
static bool is_kern_fs(int64_t fs_type) {
    switch (fs_type) {
    case 0x9fa0:     /* PROC_SUPER_MAGIC */
    case 0x62656572: /* SYSFS_MAGIC */
    case 0x73636673: /* SECURITYFS_MAGIC */
    case 0x27e0eb:   /* CGROUP_SUPER_MAGIC */
    case 0x63677270: /* CGROUP2_SUPER_MAGIC */
    case 0x64626720: /* DEBUGFS_MAGIC */
    case 0x74726163: /* TRACEFS_MAGIC */
    case 0x6165676c: /* PSTOREFS_MAGIC */
    case 0x1cd1:     /* DEVPTS_SUPER_MAGIC */
        return true;
    default:
        return false;
    }
}
#else
static bool is_kern_fs(int64_t fs_type) {
    (void)fs_type;
    return false;
}
#endif

static bool is_excluded(const char *path, size_t path_len, char *const *excludes, size_t n_excludes) {
    for (size_t i = 0; i < n_excludes; i++) {
        const char *ex = excludes[i];
        size_t ex_len = strlen(ex);
        if (ex_len == 0) continue;
        if (ex_len == 1 && ex[0] == '/') return true;
        if (path_len == ex_len && memcmp(path, ex, ex_len) == 0) return true;
        if (path_len > ex_len && path[ex_len] == '/' && memcmp(path, ex, ex_len) == 0) return true;
    }
    return false;
}

/* ── Worker structures ────────────────────────────────────────────────────── */

typedef struct {
    Node *node;
    uint64_t dev;
    uint64_t ino;
    uint64_t nlink;
} LinkRef;

typedef struct {
    int dir_fd; /* >= 0 if pre-opened via openat; -1 if open via path */
    Node *node;
    uint64_t parent_dev;
    int64_t parent_fs;
    bool is_root;
    int depth;
} DirTask;

typedef struct {
    char *name;
    size_t name_len;
    int64_t size;
    int64_t mod_time;
    uint64_t dev;
    uint64_t ino;
    uint64_t nlink;
    bool is_dir;
} WalkEntry;

typedef struct {
    Arena arena;
    unsigned char *dirent_buf;
    size_t dirent_cap;
    WalkEntry *ents;
    size_t ents_cap;
    LinkRef *links;
    size_t links_len;
    size_t links_cap;
    ScanError *errs;
    size_t errs_len;
    size_t errs_cap;
    Buf tmp_path;
} Worker;

typedef struct {
    const ScanOptions *opts;
    uint64_t root_dev;
    int max_inline_depth;
    int fd_budget;
    atomic_int open_fds;
    atomic_int_least64_t error_count;

    pthread_mutex_t mu;
    pthread_cond_t cv;
    DirTask *queue;
    size_t q_head;
    size_t q_tail;
    size_t q_count;
    size_t q_cap;
    size_t pending_tasks;
    bool done;

    char *root_err;
    Worker *workers;
    int n_workers;
} ScanPool;

static void worker_init(Worker *w) {
    memset(w, 0, sizeof(*w));
    arena_init(&w->arena);
    buf_init(&w->tmp_path, 256);
}

static void worker_cleanup_scratch(Worker *w) {
    free(w->dirent_buf);
    free(w->ents);
    free(w->links);
    free(w->errs);
    buf_free(&w->tmp_path);
    w->dirent_buf = NULL;
    w->ents = NULL;
    w->links = NULL;
    w->errs = NULL;
}

static void worker_add_link(Worker *w, Node *n, uint64_t dev, uint64_t ino, uint64_t nlink) {
    if (w->links_len == w->links_cap) {
        size_t ncap = w->links_cap ? w->links_cap * 2 : 64;
        LinkRef *p = realloc(w->links, ncap * sizeof(LinkRef));
        if (!p) return;
        w->links = p;
        w->links_cap = ncap;
    }
    w->links[w->links_len++] = (LinkRef){ .node = n, .dev = dev, .ino = ino, .nlink = nlink };
}

static void worker_add_error(Worker *w, const Node *n, const char *err_msg) {
    if (w->errs_len >= MAX_ERRORS) return;
    if (w->errs_len == w->errs_cap) {
        size_t ncap = w->errs_cap ? w->errs_cap * 2 : 16;
        if (ncap > MAX_ERRORS) ncap = MAX_ERRORS;
        ScanError *p = realloc(w->errs, ncap * sizeof(ScanError));
        if (!p) return;
        w->errs = p;
        w->errs_cap = ncap;
    }
    buf_clear(&w->tmp_path);
    buf_append_node_path(&w->tmp_path, n);
    char *pstr = strdup(w->tmp_path.data ? w->tmp_path.data : "");
    char *estr = strdup(err_msg ? err_msg : "erreur inconnue");
    if (!pstr || !estr) {
        free(pstr);
        free(estr);
        return;
    }
    w->errs[w->errs_len++] = (ScanError){ .path = pstr, .err = estr };
}

static bool pool_try_push(ScanPool *pool, DirTask t) {
    pthread_mutex_lock(&pool->mu);
    if (pool->q_count == pool->q_cap) {
        pthread_mutex_unlock(&pool->mu);
        return false;
    }
    pool->queue[pool->q_tail] = t;
    pool->q_tail = (pool->q_tail + 1) % pool->q_cap;
    pool->q_count++;
    pool->pending_tasks++;
    pthread_cond_signal(&pool->cv);
    pthread_mutex_unlock(&pool->mu);
    return true;
}

static void pool_task_done(ScanPool *pool) {
    pthread_mutex_lock(&pool->mu);
    pool->pending_tasks--;
    if (pool->pending_tasks == 0) {
        pool->done = true;
        pthread_cond_broadcast(&pool->cv);
    }
    pthread_mutex_unlock(&pool->mu);
}

static bool pool_pop(ScanPool *pool, DirTask *out) {
    pthread_mutex_lock(&pool->mu);
    while (pool->q_count == 0 && !pool->done) {
        pthread_cond_wait(&pool->cv, &pool->mu);
    }
    if (pool->q_count == 0) {
        pthread_mutex_unlock(&pool->mu);
        return false;
    }
    *out = pool->queue[pool->q_head];
    pool->q_head = (pool->q_head + 1) % pool->q_cap;
    pool->q_count--;
    pthread_mutex_unlock(&pool->mu);
    return true;
}

/* ── Directory listing (getdents64 on Linux, fdopendir/readdir elsewhere) ─── */

typedef struct {
    int64_t size;
    int64_t fs_type;
    uint64_t dev;
    int stat_errs;
    int first_stat_err;
} DirInfo;

static int list_dir_fd(Worker *w, int fd, bool is_root, uint64_t parent_dev, int64_t parent_fs,
                       size_t *out_count, DirInfo *info) {
    memset(info, 0, sizeof(*info));
    *out_count = 0;

    struct stat st;
    if (fstat(fd, &st) != 0) {
        return errno;
    }
    info->size = stat_block_bytes(&st);
    info->dev = (uint64_t)st.st_dev;

#ifdef __linux__
    if (is_root || info->dev != parent_dev || parent_fs == 0) {
        struct statfs stfs;
        if (fstatfs(fd, &stfs) == 0) {
            info->fs_type = (int64_t)stfs.f_type;
        } else {
            info->fs_type = parent_fs;
        }
    } else {
        info->fs_type = parent_fs;
    }
    if (!is_root && info->fs_type != 0 && is_kern_fs(info->fs_type)) {
        return 0;
    }

    if (!w->dirent_buf) {
        w->dirent_cap = 16u * 1024u;
        w->dirent_buf = malloc(w->dirent_cap);
        if (!w->dirent_buf) return ENOMEM;
    }

    size_t count = 0;
    for (;;) {
        long nread = syscall(SYS_getdents64, fd, w->dirent_buf, w->dirent_cap);
        if (nread < 0) {
            if (errno == EINTR) continue;
            return errno;
        }
        if (nread == 0) break;

        size_t off = 0;
        size_t limit = (size_t)nread;
        while (off + 19 < limit) {
            uint16_t reclen = 0;
            memcpy(&reclen, w->dirent_buf + off + 16, sizeof(reclen));
            if (reclen < 20 || off + reclen > limit) break;

            const char *name = (const char *)(w->dirent_buf + off + 19);
            size_t max_name = reclen - 19;
            size_t name_len = strnlen(name, max_name);
            off += reclen;

            if (name_len == 0) continue;
            if (name[0] == '.' && (name_len == 1 || (name_len == 2 && name[1] == '.'))) {
                continue;
            }

            struct stat cst;
            if (fstatat(fd, name, &cst, AT_SYMLINK_NOFOLLOW) != 0) {
                if (errno != ENOENT) {
                    info->stat_errs++;
                    if (info->first_stat_err == 0) info->first_stat_err = errno;
                }
                continue;
            }

            bool is_dir = S_ISDIR(cst.st_mode);
            if (count == w->ents_cap) {
                size_t ncap = w->ents_cap ? w->ents_cap * 2 : 128;
                WalkEntry *p = realloc(w->ents, ncap * sizeof(WalkEntry));
                if (!p) return ENOMEM;
                w->ents = p;
                w->ents_cap = ncap;
            }
            char *name_copy = arena_strndup(&w->arena, name, name_len);
            if (!name_copy) return ENOMEM;
            w->ents[count++] = (WalkEntry){
                .name = name_copy,
                .name_len = name_len,
                .size = is_dir ? 0 : stat_block_bytes(&cst),
                .mod_time = stat_mtime_sec(&cst),
                .dev = (uint64_t)cst.st_dev,
                .ino = (uint64_t)cst.st_ino,
                .nlink = (uint64_t)cst.st_nlink,
                .is_dir = is_dir,
            };
        }

        if (w->dirent_cap < 128u * 1024u && limit >= w->dirent_cap / 2) {
            unsigned char *nb = realloc(w->dirent_buf, 128u * 1024u);
            if (nb) {
                w->dirent_buf = nb;
                w->dirent_cap = 128u * 1024u;
            }
        }
    }
    *out_count = count;
    return 0;
#else
    (void)parent_dev;
    info->fs_type = parent_fs;
    int dup_fd = dup(fd);
    if (dup_fd < 0) return errno;
    DIR *dir = fdopendir(dup_fd);
    if (!dir) {
        int e = errno;
        close(dup_fd);
        return e;
    }
    size_t count = 0;
    for (;;) {
        errno = 0;
        struct dirent *de = readdir(dir);
        if (!de) {
            int e = errno;
            closedir(dir);
            if (e != 0) return e;
            break;
        }
        const char *name = de->d_name;
        size_t name_len = strlen(name);
        if (name_len == 0) continue;
        if (name[0] == '.' && (name_len == 1 || (name_len == 2 && name[1] == '.'))) {
            continue;
        }
        struct stat cst;
        if (fstatat(fd, name, &cst, AT_SYMLINK_NOFOLLOW) != 0) {
            if (errno != ENOENT) {
                info->stat_errs++;
                if (info->first_stat_err == 0) info->first_stat_err = errno;
            }
            continue;
        }
        bool is_dir = S_ISDIR(cst.st_mode);
        if (count == w->ents_cap) {
            size_t ncap = w->ents_cap ? w->ents_cap * 2 : 128;
            WalkEntry *p = realloc(w->ents, ncap * sizeof(WalkEntry));
            if (!p) { closedir(dir); return ENOMEM; }
            w->ents = p;
            w->ents_cap = ncap;
        }
        char *name_copy = arena_strndup(&w->arena, name, name_len);
        if (!name_copy) { closedir(dir); return ENOMEM; }
        w->ents[count++] = (WalkEntry){
            .name = name_copy,
            .name_len = name_len,
            .size = is_dir ? 0 : stat_block_bytes(&cst),
            .mod_time = stat_mtime_sec(&cst),
            .dev = (uint64_t)cst.st_dev,
            .ino = (uint64_t)cst.st_ino,
            .nlink = (uint64_t)cst.st_nlink,
            .is_dir = is_dir,
        };
    }
    *out_count = count;
    return 0;
#endif
}

/* ── Directory processing ─────────────────────────────────────────────────── */

static void process_dir(ScanPool *pool, Worker *w, DirTask task);

static void record_dir_open_error(ScanPool *pool, Worker *w, Node *node, bool is_root, int errnum) {
    if (is_root) {
        buf_clear(&w->tmp_path);
        buf_append_node_path(&w->tmp_path, node);
        char *msg = NULL;
        size_t need = w->tmp_path.len + strlen(describe_errno(errnum)) + 8;
        msg = malloc(need);
        if (msg) snprintf(msg, need, "%s : %s", w->tmp_path.data, describe_errno(errnum));
        pthread_mutex_lock(&pool->mu);
        if (!pool->root_err) pool->root_err = msg;
        else free(msg);
        pthread_mutex_unlock(&pool->mu);
        return;
    }
    node->flags |= FLAG_UNREADABLE;
    atomic_fetch_add_explicit(&pool->error_count, 1, memory_order_relaxed);
    worker_add_error(w, node, describe_errno(errnum));
}

static void process_dir(ScanPool *pool, Worker *w, DirTask task) {
    int fd = task.dir_fd;
    if (fd < 0) {
        buf_clear(&w->tmp_path);
        buf_append_node_path(&w->tmp_path, task.node);
        int flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
        if (!task.is_root) flags |= O_NOFOLLOW;
        fd = open(w->tmp_path.data, flags);
        if (fd < 0) {
            record_dir_open_error(pool, w, task.node, task.is_root, errno);
            return;
        }
        atomic_fetch_add_explicit(&pool->open_fds, 1, memory_order_relaxed);
    }

    size_t ent_count = 0;
    DirInfo info;
    int list_err = list_dir_fd(w, fd, task.is_root, task.parent_dev, task.parent_fs, &ent_count, &info);
    if (list_err != 0) {
        close(fd);
        atomic_fetch_sub_explicit(&pool->open_fds, 1, memory_order_relaxed);
        record_dir_open_error(pool, w, task.node, task.is_root, list_err);
        return;
    }

    if (!task.is_root && is_kern_fs(info.fs_type)) {
        close(fd);
        atomic_fetch_sub_explicit(&pool->open_fds, 1, memory_order_relaxed);
        return;
    }

    if (!task.is_root && info.dev != task.parent_dev) {
        task.node->flags |= FLAG_MOUNT_ROOT;
    }

    if (info.stat_errs > 0) {
        task.node->flags |= FLAG_UNREADABLE;
        atomic_fetch_add_explicit(&pool->error_count, 1, memory_order_relaxed);
        char msg[256];
        snprintf(msg, sizeof(msg), "%d entrée(s) illisible(s) : %s",
                 info.stat_errs, describe_errno(info.first_stat_err));
        worker_add_error(w, task.node, msg);
    }

    task.node->size = info.size;
    task.node->own_size = info.size;

    if (ent_count == 0) {
        close(fd);
        atomic_fetch_sub_explicit(&pool->open_fds, 1, memory_order_relaxed);
        return;
    }

    /* Allocate children array & nodes from worker's arena */
    Node **children = arena_alloc(&w->arena, ent_count * sizeof(Node *), alignof(Node *));
    if (!children) {
        close(fd);
        atomic_fetch_sub_explicit(&pool->open_fds, 1, memory_order_relaxed);
        return;
    }

    bool has_excludes = pool->opts->excludes_len > 0;
    size_t child_count = 0;

    /* Collect subdirs to dispatch or process inline */
    Node *inline_stack[64];
    Node **leftover = inline_stack;
    size_t leftover_len = 0;
    size_t leftover_cap = 64;

    for (size_t i = 0; i < ent_count; i++) {
        WalkEntry *e = &w->ents[i];
        if (pool->opts->same_device && pool->root_dev != 0 && e->dev != pool->root_dev) {
            continue;
        }

        Node *child = arena_alloc(&w->arena, sizeof(Node), alignof(Node));
        if (!child) break;
        memset(child, 0, sizeof(*child));
        child->name = e->name;
        child->name_len = (uint32_t)e->name_len;
        child->mod_time = e->mod_time;
        child->is_dir = e->is_dir;
        child->parent = task.node;

        if (has_excludes) {
            buf_clear(&w->tmp_path);
            buf_append_node_path(&w->tmp_path, child);
            if (is_excluded(w->tmp_path.data, w->tmp_path.len, pool->opts->excludes, pool->opts->excludes_len)) {
                continue;
            }
        }

        if (!e->is_dir) {
            child->size = e->size;
            child->file_count = 1;
            if (e->nlink > 1) {
                child->flags |= FLAG_HARDLINK;
                worker_add_link(w, child, e->dev, e->ino, e->nlink);
            }
        } else {
            /* Dispatch to worker pool WITHOUT parent calling openat (workers open in parallel) */
            bool dispatched = false;
            if (pool->n_workers > 1) {
                DirTask ct = {
                    .dir_fd = -1,
                    .node = child,
                    .parent_dev = info.dev,
                    .parent_fs = info.fs_type,
                    .is_root = false,
                    .depth = task.depth + 1,
                };
                if (pool_try_push(pool, ct)) {
                    dispatched = true;
                }
            }
            if (!dispatched) {
                if (leftover_len == leftover_cap) {
                    size_t ncap = leftover_cap * 2;
                    Node **nl = (leftover == inline_stack)
                        ? malloc(ncap * sizeof(Node *))
                        : realloc(leftover, ncap * sizeof(Node *));
                    if (nl) {
                        if (leftover == inline_stack) {
                            memcpy(nl, inline_stack, leftover_len * sizeof(Node *));
                        }
                        leftover = nl;
                        leftover_cap = ncap;
                    }
                }
                if (leftover_len < leftover_cap) {
                    leftover[leftover_len++] = child;
                }
            }
        }
        children[child_count++] = child;
    }

    task.node->children = children;
    task.node->children_len = (uint32_t)child_count;

    /* Process leftover subdirs inline: keep fd open for openat when depth is safe */
    bool keep_fd = (leftover_len > 0 && task.depth < pool->max_inline_depth &&
                    atomic_load_explicit(&pool->open_fds, memory_order_relaxed) < pool->fd_budget);
    if (!keep_fd) {
        close(fd);
        atomic_fetch_sub_explicit(&pool->open_fds, 1, memory_order_relaxed);
        fd = -1;
    }

    for (size_t i = 0; i < leftover_len; i++) {
        Node *sub = leftover[i];
        int cfd = -1;
        if (fd >= 0) {
            cfd = openat(fd, sub->name, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
            if (cfd >= 0) {
                atomic_fetch_add_explicit(&pool->open_fds, 1, memory_order_relaxed);
            } else if (errno != EMFILE && errno != ENFILE) {
                record_dir_open_error(pool, w, sub, false, errno);
                continue;
            }
        }
        DirTask ct = {
            .dir_fd = cfd,
            .node = sub,
            .parent_dev = info.dev,
            .parent_fs = info.fs_type,
            .is_root = false,
            .depth = task.depth + 1,
        };
        process_dir(pool, w, ct);
    }

    if (fd >= 0) {
        close(fd);
        atomic_fetch_sub_explicit(&pool->open_fds, 1, memory_order_relaxed);
    }
    if (leftover != inline_stack) free(leftover);
}

typedef struct {
    ScanPool *pool;
    int idx;
} WorkerArg;

static void *worker_thread(void *arg) {
    WorkerArg *wa = (WorkerArg *)arg;
    ScanPool *pool = wa->pool;
    Worker *w = &pool->workers[wa->idx];
    DirTask task;
    while (pool_pop(pool, &task)) {
        process_dir(pool, w, task);
        pool_task_done(pool);
    }
    return NULL;
}

/* ── Hardlink attribution & tree aggregation ──────────────────────────────── */

static int cmp_link_ref(const void *a, const void *b) {
    const LinkRef *la = (const LinkRef *)a;
    const LinkRef *lb = (const LinkRef *)b;
    if (la->dev != lb->dev) return la->dev < lb->dev ? -1 : 1;
    if (la->ino != lb->ino) return la->ino < lb->ino ? -1 : 1;
    return 0;
}

static int cmp_scan_error(const void *a, const void *b) {
    const ScanError *ea = (const ScanError *)a;
    const ScanError *eb = (const ScanError *)b;
    return strcmp(ea->path, eb->path);
}

static Node *lowest_common_ancestor(Node *a, Node *b) {
    size_t da = 0, db = 0;
    for (Node *p = a; p; p = p->parent) da++;
    for (Node *p = b; p; p = p->parent) db++;
    while (da > db) { a = a->parent; da--; }
    while (db > da) { b = b->parent; db--; }
    while (a && b && a != b) {
        a = a->parent;
        b = b->parent;
    }
    return a;
}

static void attribute_hardlinks(LinkRef *links, size_t n_links) {
    if (n_links == 0) return;
    qsort(links, n_links, sizeof(LinkRef), cmp_link_ref);

    for (size_t start = 0; start < n_links;) {
        size_t end = start + 1;
        while (end < n_links && links[end].dev == links[start].dev && links[end].ino == links[start].ino) {
            end++;
        }
        Node *canon = links[start].node;
        for (size_t i = start + 1; i < end; i++) {
            if (compare_node_paths(links[i].node, canon) < 0) {
                canon = links[i].node;
            }
        }
        int64_t sz = canon->size;
        for (size_t i = start; i < end; i++) {
            if (links[i].node != canon) {
                links[i].node->size = 0;
            }
        }
        if (sz > 0) {
            Node *stop = NULL;
            if ((uint64_t)(end - start) >= links[start].nlink) {
                stop = canon;
                for (size_t i = start; i < end; i++) {
                    stop = lowest_common_ancestor(stop, links[i].node);
                }
            }
            for (Node *p = canon; p && p != stop; p = p->parent) {
                p->pinned_bytes += sz;
            }
        }
        start = end;
    }
}

/* Min-heap for top files */
typedef struct {
    Node **data;
    size_t len;
    size_t cap;
} FileHeap;

static void heap_sift_up(FileHeap *h, size_t idx) {
    while (idx > 0) {
        size_t parent = (idx - 1) / 2;
        if (h->data[parent]->size <= h->data[idx]->size) break;
        Node *tmp = h->data[parent];
        h->data[parent] = h->data[idx];
        h->data[idx] = tmp;
        idx = parent;
    }
}

static void heap_sift_down(FileHeap *h, size_t idx) {
    for (;;) {
        size_t left = 2 * idx + 1;
        size_t right = left + 1;
        size_t smallest = idx;
        if (left < h->len && h->data[left]->size < h->data[smallest]->size) smallest = left;
        if (right < h->len && h->data[right]->size < h->data[smallest]->size) smallest = right;
        if (smallest == idx) break;
        Node *tmp = h->data[idx];
        h->data[idx] = h->data[smallest];
        h->data[smallest] = tmp;
        idx = smallest;
    }
}

static void heap_consider(FileHeap *h, Node *n) {
    if (h->cap == 0 || n->size <= 0) return;
    if (h->len < h->cap) {
        h->data[h->len] = n;
        heap_sift_up(h, h->len);
        h->len++;
    } else if (h->data[0]->size < n->size) {
        h->len--;
        h->data[0] = h->data[h->len];
        heap_sift_down(h, 0);
        h->data[h->len] = n;
        heap_sift_up(h, h->len);
        h->len++;
    }
}

static Node **heap_extract_desc(FileHeap *h, size_t *out_len) {
    *out_len = h->len;
    if (h->len == 0) return NULL;
    Node **out = malloc(h->len * sizeof(Node *));
    if (!out) { *out_len = 0; return NULL; }
    size_t n = h->len;
    for (size_t i = n; i > 0; i--) {
        out[i - 1] = h->data[0];
        h->len--;
        if (h->len > 0) {
            h->data[0] = h->data[h->len];
            heap_sift_down(h, 0);
        }
    }
    return out;
}

static int64_t aggregate_rec(Node *n, int64_t recent_since, FileHeap *top_h) {
    if (!n->is_dir) {
        if (n->size > 0) {
            heap_consider(top_h, n);
            if (n->mod_time >= recent_since) return n->size;
        }
        return 0;
    }
    int64_t own = n->size;
    int64_t files = 0, dirs = 0, sz = 0, rec = 0;
    for (size_t i = 0; i < n->children_len; i++) {
        Node *c = n->children[i];
        rec += aggregate_rec(c, recent_since, top_h);
        sz += c->size;
        if (c->is_dir) {
            files += c->file_count;
            dirs += 1 + c->dir_count;
            if (node_incomplete(c)) {
                n->flags |= FLAG_PARTIAL;
            }
        } else {
            files++;
        }
    }
    n->size = own + sz;
    n->file_count = (int32_t)files;
    n->dir_count = (int32_t)dirs;
    n->recent_bytes = rec;
    return rec;
}

static void collect_top_rec(const Node *n, FileHeap *h) {
    if (!n) return;
    if (!n->is_dir) {
        heap_consider(h, (Node *)n);
        return;
    }
    for (size_t i = 0; i < n->children_len; i++) {
        collect_top_rec(n->children[i], h);
    }
}

Node **collect_top_files(const Node *root, size_t limit, size_t *out_len) {
    *out_len = 0;
    if (!root || limit == 0) return NULL;
    Node **buf = malloc(limit * sizeof(Node *));
    if (!buf) return NULL;
    FileHeap h = { .data = buf, .len = 0, .cap = limit };
    collect_top_rec(root, &h);
    Node **out = heap_extract_desc(&h, out_len);
    free(buf);
    return out;
}

static int64_t analyze_rec(Node *n, int64_t recent_since, FileHeap *top_h, ScanResult *res, Buf *pbuf) {
    if (!n->is_dir) {
        if (n->size > 0) {
            heap_consider(top_h, n);
            if (n->mod_time >= recent_since) return n->size;
        }
        return 0;
    }
    if (n->flags & FLAG_UNREADABLE) {
        res->error_count++;
        if (res->errors_len < MAX_ERRORS) {
            ScanError *p = realloc(res->errors, (res->errors_len + 1) * sizeof(ScanError));
            if (p) {
                res->errors = p;
                buf_clear(pbuf);
                buf_append_node_path(pbuf, n);
                res->errors[res->errors_len].path = strdup(pbuf->data ? pbuf->data : "");
                res->errors[res->errors_len].err = strdup("illisible lors du scan");
                res->errors_len++;
            }
        }
    }
    int64_t rec = 0;
    for (size_t i = 0; i < n->children_len; i++) {
        rec += analyze_rec(n->children[i], recent_since, top_h, res, pbuf);
    }
    n->recent_bytes = rec;
    return rec;
}

void analyze_imported_tree(ScanResult *res, int64_t recent_since, size_t top_n) {
    if (!res || !res->root) return;
    res->recent_since = recent_since;
    size_t cap = top_n > 32 ? top_n : 32;
    Node **hbuf = malloc(cap * sizeof(Node *));
    if (!hbuf) return;
    FileHeap h = { .data = hbuf, .len = 0, .cap = cap };
    Buf pbuf;
    buf_init(&pbuf, 256);
    analyze_rec(res->root, recent_since, &h, res, &pbuf);
    buf_free(&pbuf);
    res->top_files = heap_extract_desc(&h, &res->top_files_len);
    free(hbuf);
    if (res->errors_len > 1) {
        qsort(res->errors, res->errors_len, sizeof(ScanError), cmp_scan_error);
    }
}

void scan_result_free(ScanResult *res) {
    if (!res) return;
    free(res->top_files);
    for (size_t i = 0; i < res->errors_len; i++) {
        free(res->errors[i].path);
        free(res->errors[i].err);
    }
    free(res->errors);
    free(res->fatal_err);
    arena_free(&res->arena);
    memset(res, 0, sizeof(*res));
}

static int select_workers(int requested, int *out_fd_budget) {
    long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
    if (ncpu < 1) ncpu = 1;
    int target = requested > 0 ? requested : (int)(ncpu * 2);
    if (target > 64) target = 64;
    if (target < 1) target = 1;

    int fd_budget = 256;
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY) {
        if (rl.rlim_cur > 48) {
            uint64_t avail = (uint64_t)rl.rlim_cur - 32;
            fd_budget = avail > 512 ? 512 : (int)avail;
        } else {
            fd_budget = 8;
        }
    }
    if (target > fd_budget / 2 && fd_budget >= 2) {
        target = fd_budget / 2;
    }
    if (target < 1) target = 1;
    *out_fd_budget = fd_budget;
    return target;
}

ScanResult scan_local(const char *root_path, const ScanOptions *opts) {
    ScanResult res;
    memset(&res, 0, sizeof(res));
    arena_init(&res.arena);

    char *abs = resolve_abs_path(root_path);
    struct stat rst;
    if (lstat(abs, &rst) != 0) {
        int e = errno;
        size_t need = strlen(abs) + strlen(describe_errno(e)) + 8;
        res.fatal_err = malloc(need);
        if (res.fatal_err) snprintf(res.fatal_err, need, "%s : %s", abs, describe_errno(e));
        free(abs);
        return res;
    }

    size_t abs_len = strlen(abs);
    char *root_name = arena_strndup(&res.arena, abs, abs_len);
    Node *root = arena_alloc(&res.arena, sizeof(Node), alignof(Node));
    if (!root_name || !root) {
        res.fatal_err = strdup("mémoire insuffisante");
        free(abs);
        return res;
    }
    memset(root, 0, sizeof(*root));
    root->name = root_name;
    root->name_len = (uint32_t)abs_len;
    root->is_dir = S_ISDIR(rst.st_mode);
    root->mod_time = stat_mtime_sec(&rst);
    free(abs);

    if (!root->is_dir) {
        root->size = stat_block_bytes(&rst);
        root->file_count = 1;
        res.root = root;
        return res;
    }

    int fd_budget = 256;
    int n_workers = select_workers(opts->workers, &fd_budget);

    ScanPool pool;
    memset(&pool, 0, sizeof(pool));
    pool.opts = opts;
    pool.root_dev = (uint64_t)rst.st_dev;
    pool.fd_budget = fd_budget;
    pool.n_workers = n_workers;
    pool.max_inline_depth = fd_budget / (n_workers * 2);
    if (pool.max_inline_depth < 4) pool.max_inline_depth = 4;
    if (pool.max_inline_depth > 32) pool.max_inline_depth = 32;
    atomic_init(&pool.open_fds, 0);
    atomic_init(&pool.error_count, 0);

    pthread_mutex_init(&pool.mu, NULL);
    pthread_cond_init(&pool.cv, NULL);
    pool.q_cap = (size_t)n_workers * 4;
    if (pool.q_cap < 16) pool.q_cap = 16;
    pool.queue = malloc(pool.q_cap * sizeof(DirTask));
    pool.workers = malloc((size_t)n_workers * sizeof(Worker));
    for (int i = 0; i < n_workers; i++) {
        worker_init(&pool.workers[i]);
    }

    DirTask root_task = {
        .dir_fd = -1,
        .node = root,
        .parent_dev = pool.root_dev,
        .parent_fs = 0,
        .is_root = true,
        .depth = 0,
    };

    if (n_workers == 1) {
        process_dir(&pool, &pool.workers[0], root_task);
    } else {
        pool.queue[0] = root_task;
        pool.q_tail = 1;
        pool.q_count = 1;
        pool.pending_tasks = 1;

        pthread_t *threads = malloc((size_t)n_workers * sizeof(pthread_t));
        WorkerArg *wargs = malloc((size_t)n_workers * sizeof(WorkerArg));
        for (int i = 0; i < n_workers; i++) {
            wargs[i] = (WorkerArg){ .pool = &pool, .idx = i };
            pthread_create(&threads[i], NULL, worker_thread, &wargs[i]);
        }
        for (int i = 0; i < n_workers; i++) {
            pthread_join(threads[i], NULL);
        }
        free(threads);
        free(wargs);
    }

    pthread_mutex_destroy(&pool.mu);
    pthread_cond_destroy(&pool.cv);
    free(pool.queue);

    size_t total_links = 0, total_errs = 0;
    for (int i = 0; i < n_workers; i++) {
        arena_merge(&res.arena, &pool.workers[i].arena);
        total_links += pool.workers[i].links_len;
        total_errs += pool.workers[i].errs_len;
    }

    if (pool.root_err) {
        res.fatal_err = pool.root_err;
        for (int i = 0; i < n_workers; i++) {
            for (size_t j = 0; j < pool.workers[i].errs_len; j++) {
                free(pool.workers[i].errs[j].path);
                free(pool.workers[i].errs[j].err);
            }
            worker_cleanup_scratch(&pool.workers[i]);
        }
        free(pool.workers);
        return res;
    }

    LinkRef *all_links = total_links ? malloc(total_links * sizeof(LinkRef)) : NULL;
    size_t lpos = 0;
    ScanError *all_errs = total_errs ? malloc(total_errs * sizeof(ScanError)) : NULL;
    size_t epos = 0;

    for (int i = 0; i < n_workers; i++) {
        if (all_links && pool.workers[i].links_len > 0) {
            memcpy(all_links + lpos, pool.workers[i].links, pool.workers[i].links_len * sizeof(LinkRef));
            lpos += pool.workers[i].links_len;
        }
        if (all_errs && pool.workers[i].errs_len > 0) {
            memcpy(all_errs + epos, pool.workers[i].errs, pool.workers[i].errs_len * sizeof(ScanError));
            epos += pool.workers[i].errs_len;
        }
        worker_cleanup_scratch(&pool.workers[i]);
    }
    free(pool.workers);

    if (all_errs && epos > 1) {
        qsort(all_errs, epos, sizeof(ScanError), cmp_scan_error);
    }
    if (epos > MAX_ERRORS) {
        for (size_t i = MAX_ERRORS; i < epos; i++) {
            free(all_errs[i].path);
            free(all_errs[i].err);
        }
        epos = MAX_ERRORS;
    }

    attribute_hardlinks(all_links, lpos);
    free(all_links);

    int64_t recent_since = (int64_t)time(NULL) - RECENT_WINDOW_SEC;
    Node *top_buf[32];
    FileHeap top_h = { .data = top_buf, .len = 0, .cap = 32 };
    aggregate_rec(root, recent_since, &top_h);

    res.root = root;
    res.top_files = heap_extract_desc(&top_h, &res.top_files_len);
    res.errors = all_errs;
    res.errors_len = epos;
    res.error_count = atomic_load(&pool.error_count);
    res.recent_since = recent_since;
    return res;
}
