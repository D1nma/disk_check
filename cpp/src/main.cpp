#include "common.hpp"

#include <cctype>
#include <cerrno>
#include <climits>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <sys/stat.h>

#ifndef DE_VERSION
#define DE_VERSION "dev"
#endif

namespace {

using namespace de;

struct Config {
    std::string mode = "global";
    std::vector<std::string> excludes;
    bool do_summary = false;
    bool do_report = false;
    bool do_tree = false;
    bool do_json = false;
    bool do_why = false;
    bool do_update = false;
    bool show_version = false;
    bool show_help = false;
    int tree_depth = 3;
    int top_n = 20;
    std::string report_dir = ".";
    int scan_workers = 0;
    bool no_snapshot = false;
    bool read_only = false;
    std::string path = ".";
    bool path_given = false;
    std::string export_file;
    std::string import_file;
    std::string prom_file;
    int prom_depth = 2;
    bool has_ssh = false;
    int ssh_jobs = 4;
};

void print_usage(FILE *out) {
    std::fprintf(out,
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

bool parse_int_strict(const char *s, int &out) {
    if (!s || !*s) return false;
    char *end = nullptr;
    errno = 0;
    long v = std::strtol(s, &end, 10);
    if (errno != 0 || !end || *end != '\0' || v < INT_MIN || v > INT_MAX) return false;
    out = static_cast<int>(v);
    return true;
}

bool match_flag(const char *arg, const char *name, const char *&val_out) {
    if (arg[0] != '-') return false;
    const char *p = arg + 1;
    if (*p == '-') p++;
    size_t nlen = std::strlen(name);
    if (std::strncmp(p, name, nlen) != 0) return false;
    if (p[nlen] == '\0') { val_out = nullptr; return true; }
    if (p[nlen] == '=') { val_out = p + nlen + 1; return true; }
    return false;
}

int parse_args(int argc, char **argv, Config &cfg) {
    bool end_flags = false;
    for (int i = 1; i < argc; i++) {
        const char *arg = argv[i];
        if (!end_flags && std::strcmp(arg, "--") == 0) { end_flags = true; continue; }
        if (end_flags || arg[0] != '-' || std::strcmp(arg, "-") == 0) {
            if (cfg.path_given) {
                std::fprintf(stderr, "Erreur : un seul chemin attendu, reçu : %s %s\n", cfg.path.c_str(), arg);
                return EXIT_USAGE_CODE;
            }
            cfg.path = arg;
            cfg.path_given = true;
            continue;
        }
        const char *val = nullptr;
        auto need_val = [&]() -> const char * {
            if (val) return val;
            if (++i >= argc) return nullptr;
            return argv[i];
        };
        if (match_flag(arg, "h", val) || match_flag(arg, "help", val)) { cfg.show_help = true; return EXIT_OK_CODE; }
        else if (match_flag(arg, "version", val)) cfg.show_version = true;
        else if (match_flag(arg, "update", val)) cfg.do_update = true;
        else if (match_flag(arg, "summary", val)) cfg.do_summary = true;
        else if (match_flag(arg, "report", val)) cfg.do_report = true;
        else if (match_flag(arg, "tree", val)) cfg.do_tree = true;
        else if (match_flag(arg, "json", val)) cfg.do_json = true;
        else if (match_flag(arg, "why", val)) cfg.do_why = true;
        else if (match_flag(arg, "no-snapshot", val)) cfg.no_snapshot = true;
        else if (match_flag(arg, "read-only", val)) cfg.read_only = true;
        else if (match_flag(arg, "ssh-sudo", val)) cfg.has_ssh = true;
        else if (match_flag(arg, "mode", val)) { auto v = need_val(); if (!v) goto missing; cfg.mode = v; }
        else if (match_flag(arg, "exclude", val)) {
            auto v = need_val(); if (!v) goto missing;
            if (!*v) { std::fprintf(stderr, "Erreur : le chemin à exclure ne peut pas être vide\n"); return EXIT_USAGE_CODE; }
            cfg.excludes.emplace_back(v);
        }
        else if (match_flag(arg, "tree-depth", val)) { auto v = need_val(); if (!v) goto missing; if (!parse_int_strict(v, cfg.tree_depth)) goto bad_int; }
        else if (match_flag(arg, "top", val)) { auto v = need_val(); if (!v) goto missing; if (!parse_int_strict(v, cfg.top_n)) goto bad_int; }
        else if (match_flag(arg, "report-dir", val)) { auto v = need_val(); if (!v) goto missing; cfg.report_dir = v; }
        else if (match_flag(arg, "scan-workers", val)) { auto v = need_val(); if (!v) goto missing; if (!parse_int_strict(v, cfg.scan_workers)) goto bad_int; }
        else if (match_flag(arg, "export", val)) { auto v = need_val(); if (!v) goto missing; cfg.export_file = v; }
        else if (match_flag(arg, "import", val)) { auto v = need_val(); if (!v) goto missing; cfg.import_file = v; }
        else if (match_flag(arg, "prom", val)) { auto v = need_val(); if (!v) goto missing; cfg.prom_file = v; }
        else if (match_flag(arg, "prom-depth", val)) { auto v = need_val(); if (!v) goto missing; if (!parse_int_strict(v, cfg.prom_depth)) goto bad_int; }
        else if (match_flag(arg, "ssh", val) || match_flag(arg, "hosts-file", val) ||
                 match_flag(arg, "ssh-opt", val) || match_flag(arg, "ssh-binary", val) ||
                 match_flag(arg, "ssh-timeout", val)) {
            if (!need_val()) goto missing;
            cfg.has_ssh = true;
        }
        else if (match_flag(arg, "ssh-jobs", val)) { auto v = need_val(); if (!v) goto missing; if (!parse_int_strict(v, cfg.ssh_jobs)) goto bad_int; }
        else {
            std::fprintf(stderr, "flag provided but not defined: %s\n", arg);
            print_usage(stderr);
            return EXIT_USAGE_CODE;
        }
        continue;
    missing:
        std::fprintf(stderr, "flag needs an argument: %s\n", arg);
        return EXIT_USAGE_CODE;
    bad_int:
        std::fprintf(stderr, "invalid value for flag %s\n", arg);
        return EXIT_USAGE_CODE;
    }

    if (cfg.scan_workers < 0 || cfg.scan_workers > 64) {
        std::fprintf(stderr, "Erreur : --scan-workers doit être entre 0 et 64\n");
        return EXIT_USAGE_CODE;
    }
    if (cfg.mode != "global" && cfg.mode != "partition") {
        std::fprintf(stderr, "Erreur : --mode invalide \"%s\" (global ou partition)\n", cfg.mode.c_str());
        return EXIT_USAGE_CODE;
    }
    if (cfg.top_n < 1) { std::fprintf(stderr, "Erreur : --top doit être >= 1\n"); return EXIT_USAGE_CODE; }
    if (cfg.ssh_jobs < 1) { std::fprintf(stderr, "Erreur : --ssh-jobs doit être >= 1\n"); return EXIT_USAGE_CODE; }
    if (!cfg.import_file.empty() && cfg.has_ssh) {
        std::fprintf(stderr, "Erreur : --import et --ssh sont incompatibles\n");
        return EXIT_USAGE_CODE;
    }
    if (cfg.export_file == "-" && (cfg.do_summary || cfg.do_json || cfg.do_tree)) {
        std::fprintf(stderr, "Erreur : --export - occupe la sortie standard : incompatible avec --summary/--json/--tree\n");
        return EXIT_USAGE_CODE;
    }
    return -1;
}

std::string report_safe_name(const Node *root, const std::string &host, bool imported) {
    std::string full = node_path_str(root);
    auto slash = full.rfind('/');
    std::string base = (slash != std::string::npos) ? full.substr(slash + 1) : full;
    if (base.empty() || base == "." || base == "/") base = "root";
    std::string raw = (imported && !host.empty()) ? (host + "_" + base) : base;
    std::string out;
    for (unsigned char c : raw) {
        if (out.size() >= 80) break;
        out.push_back((std::isalnum(c) || c == '_' || c == '-') ? static_cast<char>(c) : '_');
    }
    size_t s = 0, e = out.size();
    while (s < e && (out[s] == '_' || out[s] == '-')) s++;
    while (e > s && (out[e - 1] == '_' || out[e - 1] == '-')) e--;
    return (e == s) ? "root" : out.substr(s, e - s);
}

int mkdir_p(const std::string &dir) {
    std::string tmp = dir;
    if (tmp.empty()) return 0;
    if (tmp.back() == '/') tmp.pop_back();
    for (size_t i = 1; i < tmp.size(); i++) {
        if (tmp[i] == '/') {
            tmp[i] = '\0';
            if (::mkdir(tmp.c_str(), 0755) != 0 && errno != EEXIST) return -1;
            tmp[i] = '/';
        }
    }
    if (::mkdir(tmp.c_str(), 0755) != 0 && errno != EEXIST) return -1;
    return 0;
}

} // namespace

int main(int argc, char **argv) {
    Config cfg;
    int prc = parse_args(argc, argv, cfg);
    if (prc >= 0) {
        if (cfg.show_help) print_usage(stdout);
        return prc;
    }
    if (cfg.show_version) {
        std::printf("disk-explorer %s\n", DE_VERSION);
        return EXIT_OK_CODE;
    }
    if (cfg.do_update || cfg.do_why || cfg.has_ssh) {
        const char *feat = cfg.has_ssh ? "--ssh" : (cfg.do_why ? "--why" : "--update");
        std::fprintf(stderr, "Erreur : %s non couvert dans le prototype C++ (analyse locale uniquement)\n", feat);
        return EXIT_FATAL_CODE;
    }

    for (auto &ex : cfg.excludes) ex = resolve_abs_path(ex);

    ScanResult res;
    DiskInfo disk;
    std::string host;
    bool imported = false;

    if (!cfg.import_file.empty()) {
        imported = true;
        FILE *in = stdin;
        if (cfg.import_file != "-") {
            in = std::fopen(cfg.import_file.c_str(), "rb");
            if (!in) {
                std::fprintf(stderr, "Erreur : %s : %s\n", cfg.import_file.c_str(), describe_errno(errno));
                return EXIT_FATAL_CODE;
            }
        }
        NcduMeta meta;
        std::string err;
        int r = read_ncdu(in, res, meta, err);
        if (in != stdin) std::fclose(in);
        if (r != 0) {
            std::fprintf(stderr, "Erreur : %s\n", err.empty() ? "import ncdu invalide" : err.c_str());
            return EXIT_FATAL_CODE;
        }
        disk = {meta.fs_total, meta.fs_used, meta.fs_avail};
        host = meta.host;
    } else {
        ScanOptions opts;
        opts.same_device = (cfg.mode == "partition");
        opts.excludes = cfg.excludes;
        opts.workers = cfg.scan_workers;
        res = scan_local(cfg.path, opts);
        if (!res.fatal_err.empty() || !res.root) {
            std::fprintf(stderr, "Erreur : %s\n", res.fatal_err.empty() ? "scan interrompu" : res.fatal_err.c_str());
            return EXIT_FATAL_CODE;
        }
        disk = get_disk_info(cfg.path);
        char hbuf[256] = {};
        if (::gethostname(hbuf, sizeof(hbuf) - 1) == 0) host = hbuf;
    }

    int exit_code = res.error_count > 0 ? EXIT_PARTIAL_CODE : EXIT_OK_CODE;
    time_t now = std::time(nullptr);
    std::string err;

    if (!cfg.export_file.empty()) {
        struct Ctx { const Node *root; NcduMeta meta; };
        Ctx ctx{res.root, {"disk-explorer", DE_VERSION, static_cast<int64_t>(now), host, disk.total, disk.used, disk.avail}};
        if (cfg.export_file == "-") {
            if (write_ncdu(stdout, ctx.root, ctx.meta) != 0) {
                std::fprintf(stderr, "Erreur : écriture export ncdu\n");
                return EXIT_FATAL_CODE;
            }
        } else {
            auto cb = [](FILE *f, void *p) -> int {
                auto *c = static_cast<Ctx *>(p);
                return write_ncdu(f, c->root, c->meta);
            };
            if (write_atomic_file(cfg.export_file, cb, &ctx, false, err) != 0) {
                std::fprintf(stderr, "Erreur : %s\n", err.c_str());
                return EXIT_FATAL_CODE;
            }
        }
    }

    if (!cfg.prom_file.empty()) {
        struct Ctx { const Node *root; int depth; std::string host; int64_t ts; };
        Ctx ctx{res.root, cfg.prom_depth, host, static_cast<int64_t>(now)};
        auto cb = [](FILE *f, void *p) -> int {
            auto *c = static_cast<Ctx *>(p);
            return write_prom(f, c->root, c->depth, 0, c->host, c->ts);
        };
        if (write_atomic_file(cfg.prom_file, cb, &ctx, false, err) != 0) {
            std::fprintf(stderr, "Erreur : %s\n", err.c_str());
            return EXIT_FATAL_CODE;
        }
    }

    if (cfg.do_report) {
        if (mkdir_p(cfg.report_dir) != 0) {
            std::fprintf(stderr, "Erreur : %s : %s\n", cfg.report_dir.c_str(), std::strerror(errno));
            return EXIT_FATAL_CODE;
        }
        std::string safe = report_safe_name(res.root, host, imported);
        struct tm lt; ::localtime_r(&now, &lt);
        char ts[32]; std::strftime(ts, sizeof(ts), "%Y-%m-%d_%H-%M-%S", &lt);
        struct Ctx { const ScanResult *res; DiskInfo disk; int top_n; time_t now; };
        Ctx ctx{&res, disk, cfg.top_n, now};
        auto cb = [](FILE *f, void *p) -> int {
            auto *c = static_cast<Ctx *>(p);
            display_summary(f, *c->res, c->disk, c->top_n, c->now);
            return std::ferror(f) ? -1 : 0;
        };
        for (int idx = 1; idx < 1000; idx++) {
            std::string rpath = cfg.report_dir + "/Report_" + safe + "_" + ts +
                                (idx == 1 ? ".txt" : ("_" + std::to_string(idx) + ".txt"));
            err.clear();
            int rc = write_atomic_file(rpath, cb, &ctx, true, err);
            if (rc == 0) { std::printf("Rapport créé : %s\n", rpath.c_str()); break; }
            if (rc == -2) continue;
            std::fprintf(stderr, "Erreur : %s\n", err.c_str());
            return EXIT_FATAL_CODE;
        }
    }

    if (cfg.do_json) {
        if (display_summary_json(stdout, res, disk, cfg.top_n, now) != 0) {
            std::fprintf(stderr, "Erreur : écriture JSON\n");
            return EXIT_FATAL_CODE;
        }
    } else if (cfg.do_tree) {
        display_tree(stdout, res.root, cfg.tree_depth);
        if (res.error_count > 0) {
            std::fprintf(stderr, "Avertissement : %lld dossier(s) illisible(s), tailles sous-estimées\n",
                         (long long)res.error_count);
        }
    } else if (cfg.do_summary) {
        display_summary(stdout, res, disk, cfg.top_n, now);
    } else if (cfg.do_report || !cfg.export_file.empty() || !cfg.prom_file.empty()) {
        /* quiet */
    } else {
        display_summary(stdout, res, disk, cfg.top_n, now);
    }

    return exit_code;
}
