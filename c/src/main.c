#define _GNU_SOURCE
#include "common.h"

#include <ctype.h>
#include <errno.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef DE_VERSION
#define DE_VERSION "dev"
#endif

typedef struct {
    const char *mode;
    char **excludes;
    size_t excludes_len;
    size_t excludes_cap;
    bool do_summary;
    bool do_report;
    bool do_tree;
    bool do_json;
    bool do_why;
    bool do_update;
    bool show_version;
    bool show_help;
    int tree_depth;
    int top_n;
    const char *report_dir;
    int scan_workers;
    bool no_snapshot;
    bool read_only;
    const char *path;
    bool path_given;
    const char *export_file;
    const char *import_file;
    const char *prom_file;
    int prom_depth;
    bool has_ssh;
    int ssh_jobs;
} Config;

static void print_usage(FILE *out) {
    fprintf(out,
        "Usage: disk-explorer [OPTIONS] [PATH]\n"
        "  --version           Affiche la version et quitte\n"
        "  --mode MODE         global (défaut) ou partition (même périphérique, comme du -x)\n"
        "  --exclude PATH      Chemin à ignorer (répétable)\n"
        "  --summary           Affiche un résumé et quitte\n"
        "  --report            Écrit le résumé dans un fichier et quitte\n"
        "  --report-dir DIR    Dossier de sortie pour --report (défaut: .)\n"
        "  --tree              Affiche l'arborescence et quitte\n"
        "  --tree-depth N      Profondeur max pour --tree (défaut: 3)\n"
        "  --json              Résumé au format JSON sur la sortie standard\n"
        "  --top N             Nombre d'entrées dans --summary/--report/--json (défaut: 20)\n"
        "  --scan-workers N    Workers de scan max (0 = auto, 1-64)\n"
        "  --no-snapshot       N'enregistre pas d'instantané\n"
        "  --export FILE       Écrit le scan au format JSON de ncdu (- = stdout)\n"
        "  --import FILE       Lit un export JSON ncdu (- = stdin) au lieu de scanner\n"
        "  --prom FILE         Écrit des métriques Prometheus\n"
        "  --prom-depth N      Profondeur max pour --prom (défaut: 2)\n");
}

static bool parse_int_strict(const char *s, int *out) {
    if (!s || !*s) return false;
    char *end = NULL;
    errno = 0;
    long v = strtol(s, &end, 10);
    if (errno != 0 || !end || *end != '\0' || v < INT_MIN || v > INT_MAX) return false;
    *out = (int)v;
    return true;
}

static void add_exclude(Config *cfg, const char *p) {
    if (cfg->excludes_len == cfg->excludes_cap) {
        size_t ncap = cfg->excludes_cap ? cfg->excludes_cap * 2 : 8;
        char **np = realloc(cfg->excludes, ncap * sizeof(char *));
        if (!np) return;
        cfg->excludes = np;
        cfg->excludes_cap = ncap;
    }
    cfg->excludes[cfg->excludes_len++] = strdup(p);
}

static bool match_flag(const char *arg, const char *name, const char **val_out) {
    if (arg[0] != '-') return false;
    const char *p = arg + 1;
    if (*p == '-') p++;
    size_t nlen = strlen(name);
    if (strncmp(p, name, nlen) != 0) return false;
    if (p[nlen] == '\0') {
        *val_out = NULL;
        return true;
    }
    if (p[nlen] == '=') {
        *val_out = p + nlen + 1;
        return true;
    }
    return false;
}

static int parse_args(int argc, char **argv, Config *cfg) {
    memset(cfg, 0, sizeof(*cfg));
    cfg->mode = "global";
    cfg->tree_depth = 3;
    cfg->top_n = 20;
    cfg->report_dir = ".";
    cfg->prom_depth = 2;
    cfg->ssh_jobs = 4;
    cfg->path = ".";

    bool end_flags = false;
    for (int i = 1; i < argc; i++) {
        const char *arg = argv[i];
        if (!end_flags && strcmp(arg, "--") == 0) {
            end_flags = true;
            continue;
        }
        if (end_flags || arg[0] != '-' || strcmp(arg, "-") == 0) {
            if (cfg->path_given) {
                fprintf(stderr, "Erreur : un seul chemin attendu, reçu : %s %s\n", cfg->path, arg);
                return EXIT_USAGE;
            }
            cfg->path = arg;
            cfg->path_given = true;
            continue;
        }

        const char *val = NULL;
        if (match_flag(arg, "h", &val) || match_flag(arg, "help", &val)) {
            cfg->show_help = true;
            return EXIT_OK;
        } else if (match_flag(arg, "version", &val)) {
            cfg->show_version = true;
        } else if (match_flag(arg, "update", &val)) {
            cfg->do_update = true;
        } else if (match_flag(arg, "summary", &val)) {
            cfg->do_summary = true;
        } else if (match_flag(arg, "report", &val)) {
            cfg->do_report = true;
        } else if (match_flag(arg, "tree", &val)) {
            cfg->do_tree = true;
        } else if (match_flag(arg, "json", &val)) {
            cfg->do_json = true;
        } else if (match_flag(arg, "why", &val)) {
            cfg->do_why = true;
        } else if (match_flag(arg, "no-snapshot", &val)) {
            cfg->no_snapshot = true;
        } else if (match_flag(arg, "read-only", &val)) {
            cfg->read_only = true;
        } else if (match_flag(arg, "ssh-sudo", &val)) {
            cfg->has_ssh = true;
        } else if (match_flag(arg, "mode", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            cfg->mode = val;
        } else if (match_flag(arg, "exclude", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            if (!val[0]) {
                fprintf(stderr, "Erreur : le chemin à exclure ne peut pas être vide\n");
                return EXIT_USAGE;
            }
            add_exclude(cfg, val);
        } else if (match_flag(arg, "tree-depth", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            if (!parse_int_strict(val, &cfg->tree_depth)) goto bad_int;
        } else if (match_flag(arg, "top", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            if (!parse_int_strict(val, &cfg->top_n)) goto bad_int;
        } else if (match_flag(arg, "report-dir", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            cfg->report_dir = val;
        } else if (match_flag(arg, "scan-workers", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            if (!parse_int_strict(val, &cfg->scan_workers)) goto bad_int;
        } else if (match_flag(arg, "export", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            cfg->export_file = val;
        } else if (match_flag(arg, "import", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            cfg->import_file = val;
        } else if (match_flag(arg, "prom", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            cfg->prom_file = val;
        } else if (match_flag(arg, "prom-depth", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            if (!parse_int_strict(val, &cfg->prom_depth)) goto bad_int;
        } else if (match_flag(arg, "ssh", &val) || match_flag(arg, "hosts-file", &val) ||
                   match_flag(arg, "ssh-opt", &val) || match_flag(arg, "ssh-binary", &val) ||
                   match_flag(arg, "ssh-timeout", &val)) {
            if (!val) { if (++i >= argc) goto missing; }
            cfg->has_ssh = true;
        } else if (match_flag(arg, "ssh-jobs", &val)) {
            if (!val) { if (++i >= argc) goto missing; val = argv[i]; }
            if (!parse_int_strict(val, &cfg->ssh_jobs)) goto bad_int;
        } else {
            fprintf(stderr, "flag provided but not defined: %s\n", arg);
            print_usage(stderr);
            return EXIT_USAGE;
        }
        continue;
    missing:
        fprintf(stderr, "flag needs an argument: %s\n", arg);
        return EXIT_USAGE;
    bad_int:
        fprintf(stderr, "invalid value for flag %s\n", arg);
        return EXIT_USAGE;
    }

    if (cfg->scan_workers < 0 || cfg->scan_workers > 64) {
        fprintf(stderr, "Erreur : --scan-workers doit être entre 0 et 64\n");
        return EXIT_USAGE;
    }
    if (strcmp(cfg->mode, "global") != 0 && strcmp(cfg->mode, "partition") != 0) {
        fprintf(stderr, "Erreur : --mode invalide \"%s\" (global ou partition)\n", cfg->mode);
        return EXIT_USAGE;
    }
    if (cfg->top_n < 1) {
        fprintf(stderr, "Erreur : --top doit être >= 1\n");
        return EXIT_USAGE;
    }
    if (cfg->ssh_jobs < 1) {
        fprintf(stderr, "Erreur : --ssh-jobs doit être >= 1\n");
        return EXIT_USAGE;
    }
    if (cfg->import_file && cfg->import_file[0] && cfg->has_ssh) {
        fprintf(stderr, "Erreur : --import et --ssh sont incompatibles\n");
        return EXIT_USAGE;
    }
    if (cfg->export_file && strcmp(cfg->export_file, "-") == 0 &&
        (cfg->do_summary || cfg->do_json || cfg->do_tree)) {
        fprintf(stderr, "Erreur : --export - occupe la sortie standard : incompatible avec --summary/--json/--tree\n");
        return EXIT_USAGE;
    }
    return -1; /* continue */
}

/* ── Output callbacks for atomic writes ───────────────────────────────────── */

typedef struct {
    const Node *root;
    NcduMeta meta;
} NcduWriteCtx;

static int ncdu_write_cb(FILE *f, void *ctx) {
    NcduWriteCtx *c = (NcduWriteCtx *)ctx;
    return write_ncdu(f, c->root, &c->meta);
}

typedef struct {
    const Node *root;
    int max_depth;
    const char *host;
    int64_t ts;
} PromWriteCtx;

static int prom_write_cb(FILE *f, void *ctx) {
    PromWriteCtx *c = (PromWriteCtx *)ctx;
    return write_prom(f, c->root, c->max_depth, 0, c->host, c->ts);
}

typedef struct {
    const ScanResult *res;
    DiskInfo disk;
    int top_n;
    time_t now;
} ReportWriteCtx;

static int report_write_cb(FILE *f, void *ctx) {
    ReportWriteCtx *c = (ReportWriteCtx *)ctx;
    display_summary(f, c->res, c->disk, c->top_n, c->now);
    return ferror(f) ? -1 : 0;
}

static void report_safe_name(const Node *root, const char *host, bool imported, char *out, size_t out_sz) {
    Buf pbuf;
    buf_init(&pbuf, 256);
    buf_append_node_path(&pbuf, root);
    const char *base = strrchr(pbuf.data, '/');
    base = base ? base + 1 : pbuf.data;
    if (!base[0] || strcmp(base, ".") == 0 || strcmp(base, "/") == 0) base = "root";

    Buf raw;
    buf_init(&raw, 128);
    if (imported && host && host[0]) {
        buf_append_str(&raw, host);
        buf_append_char(&raw, '_');
    }
    buf_append_str(&raw, base);

    size_t pos = 0;
    for (size_t i = 0; i < raw.len && pos < 80 && pos + 1 < out_sz; i++) {
        unsigned char c = (unsigned char)raw.data[i];
        if (isalnum(c) || c == '_' || c == '-') out[pos++] = (char)c;
        else out[pos++] = '_';
    }
    out[pos] = '\0';
    /* Trim leading/trailing '_' and '-' */
    size_t s = 0;
    while (s < pos && (out[s] == '_' || out[s] == '-')) s++;
    while (pos > s && (out[pos - 1] == '_' || out[pos - 1] == '-')) pos--;
    if (pos == s) {
        snprintf(out, out_sz, "root");
    } else {
        memmove(out, out + s, pos - s);
        out[pos - s] = '\0';
    }
    buf_free(&pbuf);
    buf_free(&raw);
}

static int mkdir_p(const char *dir) {
    char tmp[PATH_MAX];
    snprintf(tmp, sizeof(tmp), "%s", dir);
    size_t len = strlen(tmp);
    if (len == 0) return 0;
    if (tmp[len - 1] == '/') tmp[len - 1] = '\0';
    for (char *p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = '\0';
            if (mkdir(tmp, 0755) != 0 && errno != EEXIST) return -1;
            *p = '/';
        }
    }
    if (mkdir(tmp, 0755) != 0 && errno != EEXIST) return -1;
    return 0;
}

int main(int argc, char **argv) {
    Config cfg;
    int prc = parse_args(argc, argv, &cfg);
    if (prc >= 0) {
        if (cfg.show_help) print_usage(stdout);
        for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
        free(cfg.excludes);
        return prc;
    }

    if (cfg.show_version) {
        printf("disk-explorer %s\n", DE_VERSION);
        for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
        free(cfg.excludes);
        return EXIT_OK;
    }

    if (cfg.do_update || cfg.do_why || cfg.has_ssh) {
        const char *feat = cfg.has_ssh ? "--ssh" : (cfg.do_why ? "--why" : "--update");
        fprintf(stderr, "Erreur : %s non couvert dans le prototype C (analyse locale uniquement)\n", feat);
        for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
        free(cfg.excludes);
        return EXIT_FATAL;
    }

    /* Resolve excludes to absolute paths */
    for (size_t i = 0; i < cfg.excludes_len; i++) {
        char *abs = resolve_abs_path(cfg.excludes[i]);
        free(cfg.excludes[i]);
        cfg.excludes[i] = abs;
    }

    ScanResult res;
    DiskInfo disk = {0, 0, 0};
    char host[256] = {0};
    bool imported = false;

    if (cfg.import_file && cfg.import_file[0]) {
        imported = true;
        FILE *in = stdin;
        if (strcmp(cfg.import_file, "-") != 0) {
            in = fopen(cfg.import_file, "rb");
            if (!in) {
                fprintf(stderr, "Erreur : %s : %s\n", cfg.import_file, describe_errno(errno));
                for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
                free(cfg.excludes);
                return EXIT_FATAL;
            }
        }
        NcduMeta meta;
        char errbuf[256] = {0};
        int r = read_ncdu(in, &res, &meta, errbuf, sizeof(errbuf));
        if (in != stdin) fclose(in);
        if (r != 0) {
            fprintf(stderr, "Erreur : %s\n", errbuf[0] ? errbuf : "import ncdu invalide");
            for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
            free(cfg.excludes);
            return EXIT_FATAL;
        }
        disk = (DiskInfo){ .total = meta.fs_total, .used = meta.fs_used, .avail = meta.fs_avail };
        if (meta.host) snprintf(host, sizeof(host), "%s", meta.host);
        ncdu_meta_free(&meta);
    } else {
        ScanOptions opts = {
            .same_device = strcmp(cfg.mode, "partition") == 0,
            .excludes = cfg.excludes,
            .excludes_len = cfg.excludes_len,
            .workers = cfg.scan_workers,
        };
        res = scan_local(cfg.path, &opts);
        if (res.fatal_err || !res.root) {
            fprintf(stderr, "Erreur : %s\n", res.fatal_err ? res.fatal_err : "scan interrompu");
            scan_result_free(&res);
            for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
            free(cfg.excludes);
            return EXIT_FATAL;
        }
        disk = get_disk_info(cfg.path);
        if (gethostname(host, sizeof(host) - 1) != 0) host[0] = '\0';
    }

    int exit_code = res.error_count > 0 ? EXIT_PARTIAL : EXIT_OK;
    time_t now = time(NULL);
    char errbuf[512] = {0};

    if (cfg.export_file && cfg.export_file[0]) {
        NcduWriteCtx wctx = {
            .root = res.root,
            .meta = {
                .progname = "disk-explorer",
                .progver = DE_VERSION,
                .timestamp = (int64_t)now,
                .host = host[0] ? host : NULL,
                .fs_total = disk.total,
                .fs_used = disk.used,
                .fs_avail = disk.avail,
            },
        };
        if (strcmp(cfg.export_file, "-") == 0) {
            if (write_ncdu(stdout, wctx.root, &wctx.meta) != 0) {
                fprintf(stderr, "Erreur : écriture export ncdu\n");
                exit_code = EXIT_FATAL;
                goto cleanup;
            }
        } else {
            if (write_atomic_file(cfg.export_file, ncdu_write_cb, &wctx, false, errbuf, sizeof(errbuf)) != 0) {
                fprintf(stderr, "Erreur : %s\n", errbuf);
                exit_code = EXIT_FATAL;
                goto cleanup;
            }
        }
    }

    if (cfg.prom_file && cfg.prom_file[0]) {
        PromWriteCtx pctx = {
            .root = res.root,
            .max_depth = cfg.prom_depth,
            .host = host[0] ? host : NULL,
            .ts = (int64_t)now,
        };
        if (write_atomic_file(cfg.prom_file, prom_write_cb, &pctx, false, errbuf, sizeof(errbuf)) != 0) {
            fprintf(stderr, "Erreur : %s\n", errbuf);
            exit_code = EXIT_FATAL;
            goto cleanup;
        }
    }

    if (cfg.do_report) {
        if (mkdir_p(cfg.report_dir) != 0) {
            fprintf(stderr, "Erreur : %s : %s\n", cfg.report_dir, strerror(errno));
            exit_code = EXIT_FATAL;
            goto cleanup;
        }
        char safe[96];
        report_safe_name(res.root, host, imported, safe, sizeof(safe));
        struct tm lt;
        localtime_r(&now, &lt);
        char ts[32];
        strftime(ts, sizeof(ts), "%Y-%m-%d_%H-%M-%S", &lt);
        ReportWriteCtx rctx = { .res = &res, .disk = disk, .top_n = cfg.top_n, .now = now };
        char rpath[PATH_MAX];
        for (int idx = 1; idx < 1000; idx++) {
            if (idx == 1) snprintf(rpath, sizeof(rpath), "%s/Report_%s_%s.txt", cfg.report_dir, safe, ts);
            else          snprintf(rpath, sizeof(rpath), "%s/Report_%s_%s_%d.txt", cfg.report_dir, safe, ts, idx);
            errbuf[0] = '\0';
            int rc = write_atomic_file(rpath, report_write_cb, &rctx, true, errbuf, sizeof(errbuf));
            if (rc == 0) {
                printf("Rapport créé : %s\n", rpath);
                break;
            }
            if (rc == -2) continue; /* EEXIST */
            fprintf(stderr, "Erreur : %s\n", errbuf);
            exit_code = EXIT_FATAL;
            goto cleanup;
        }
    }

    if (cfg.do_json) {
        if (display_summary_json(stdout, &res, disk, cfg.top_n, now) != 0) {
            fprintf(stderr, "Erreur : écriture JSON\n");
            exit_code = EXIT_FATAL;
            goto cleanup;
        }
    } else if (cfg.do_tree) {
        display_tree(stdout, res.root, cfg.tree_depth);
        if (res.error_count > 0) {
            fprintf(stderr, "Avertissement : %lld dossier(s) illisible(s), tailles sous-estimées\n",
                    (long long)res.error_count);
        }
    } else if (cfg.do_summary) {
        display_summary(stdout, &res, disk, cfg.top_n, now);
    } else if (cfg.do_report || (cfg.export_file && cfg.export_file[0]) || (cfg.prom_file && cfg.prom_file[0])) {
        /* quiet */
    } else {
        display_summary(stdout, &res, disk, cfg.top_n, now);
    }

cleanup:
    scan_result_free(&res);
    for (size_t i = 0; i < cfg.excludes_len; i++) free(cfg.excludes[i]);
    free(cfg.excludes);
    return exit_code;
}
