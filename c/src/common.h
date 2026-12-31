#ifndef DISK_EXPLORER_COMMON_H
#define DISK_EXPLORER_COMMON_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <time.h>

#define EXIT_OK      0
#define EXIT_FATAL   1
#define EXIT_PARTIAL 2
#define EXIT_USAGE   64

#define FLAG_UNREADABLE (1u << 0)
#define FLAG_PARTIAL    (1u << 1)
#define FLAG_HARDLINK   (1u << 2)
#define FLAG_MOUNT_ROOT (1u << 3)

#define MAX_ERRORS 1000
#define RECENT_WINDOW_SEC (24 * 3600)

typedef struct Node Node;

struct Node {
    const char *name;
    Node *parent;
    Node **children;
    int64_t size;
    int64_t own_size;
    int64_t mod_time;
    int64_t pinned_bytes; /* bytes in size pinned by external hardlinks */
    int64_t recent_bytes; /* for dirs: bytes of files modified since recent_since */
    uint32_t name_len;
    uint32_t children_len;
    int32_t file_count;
    int32_t dir_count;
    uint16_t flags;
    bool is_dir;
};

static inline bool node_incomplete(const Node *n) {
    return (n->flags & (FLAG_UNREADABLE | FLAG_PARTIAL)) != 0;
}

static inline int64_t node_freeable(const Node *n) {
    if (!n) return 0;
    int64_t f = n->size - n->pinned_bytes;
    return f < 0 ? 0 : f;
}

typedef struct {
    char *path;
    char *err;
} ScanError;

typedef struct {
    int64_t total;
    int64_t used;
    int64_t avail;
} DiskInfo;

typedef struct {
    char *progname;
    char *progver;
    int64_t timestamp;
    char *host;
    int64_t fs_total;
    int64_t fs_used;
    int64_t fs_avail;
} NcduMeta;

/* Arena storage kept alive for the lifetime of the tree */
typedef struct ArenaChunk {
    struct ArenaChunk *next;
    size_t used;
    size_t cap;
    unsigned char data[];
} ArenaChunk;

typedef struct {
    ArenaChunk *chunks;
} Arena;

typedef struct {
    bool same_device;
    char **excludes;
    size_t excludes_len;
    int workers;
} ScanOptions;

typedef struct {
    Node *root;
    Node **top_files;
    size_t top_files_len;
    ScanError *errors;
    size_t errors_len;
    int64_t error_count;
    int64_t recent_since;
    Arena arena; /* owns all nodes, strings, and child arrays */
    char *fatal_err;
} ScanResult;

/* Dynamic byte buffer */
typedef struct {
    char *data;
    size_t len;
    size_t cap;
    bool oom;
} Buf;

void buf_init(Buf *b, size_t initial_cap);
void buf_free(Buf *b);
void buf_clear(Buf *b);
void buf_reserve(Buf *b, size_t extra);
void buf_append(Buf *b, const char *s, size_t n);
void buf_append_str(Buf *b, const char *s);
void buf_append_char(Buf *b, char c);
void buf_append_i64(Buf *b, int64_t v);
void buf_append_u64(Buf *b, uint64_t v);
void buf_append_printf(Buf *b, const char *fmt, ...) __attribute__((format(printf, 2, 3)));

/* Arena helpers */
void arena_init(Arena *a);
void arena_free(Arena *a);
void arena_merge(Arena *dst, Arena *src);
void *arena_alloc(Arena *a, size_t size, size_t align);
char *arena_strndup(Arena *a, const char *s, size_t n);

/* String & path helpers */
void buf_append_textsafe(Buf *b, const char *s, size_t n);
void buf_append_json_str(Buf *b, const char *s, size_t n);
void buf_append_prom_label(Buf *b, const char *s, size_t n);
void buf_append_size(Buf *b, int64_t size);
void buf_append_node_path(Buf *b, const Node *n);
int compare_node_paths(const Node *a, const Node *b);
const char *describe_errno(int errnum);
char *resolve_abs_path(const char *path);
DiskInfo get_disk_info(const char *path);

/* Atomic file writing */
typedef int (*WriteCallback)(FILE *f, void *ctx);
int write_atomic_file(const char *path, WriteCallback cb, void *ctx, bool exclusive, char *errbuf, size_t errbuf_sz);

/* Scanner */
void scan_result_free(ScanResult *res);
ScanResult scan_local(const char *root_path, const ScanOptions *opts);
void analyze_imported_tree(ScanResult *res, int64_t recent_since, size_t top_n);
Node **collect_top_files(const Node *root, size_t limit, size_t *out_len);

/* Display */
void display_summary(FILE *out, const ScanResult *res, DiskInfo disk, int top_n, time_t now);
int display_summary_json(FILE *out, const ScanResult *res, DiskInfo disk, int top_n, time_t now);
void display_tree(FILE *out, const Node *root, int max_depth);

/* Export / Import */
int write_ncdu(FILE *out, const Node *root, const NcduMeta *meta);
int read_ncdu(FILE *in, ScanResult *out_res, NcduMeta *out_meta, char *errbuf, size_t errbuf_sz);
void ncdu_meta_free(NcduMeta *m);
int write_prom(FILE *out, const Node *root, int max_depth, int64_t min_bytes, const char *host, int64_t timestamp);

#endif /* DISK_EXPLORER_COMMON_H */
