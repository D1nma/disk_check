#!/usr/bin/env bash

# Shim : garantit Bash >= 4.4 avant toute syntaxe incompatible.
# Gardé par BASH_SOURCE[0]==$0 pour ne pas re-exec quand le script est sourcé (tests).
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
    _self="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/$(basename -- "${BASH_SOURCE[0]}")"
    for _bash in /opt/homebrew/bin/bash /usr/local/bin/bash; do
      [[ -x "$_bash" ]] && exec "$_bash" -- "$_self" "$@"
    done
    printf 'Erreur: Bash >= 4.4 requis.\nSur macOS: brew install bash\nPuis relancer: /opt/homebrew/bin/bash %s\n' "${BASH_SOURCE[0]}" >&2
    exit 1
  fi
fi

# === MODULE: main ===

set -u -o pipefail

# Reconnect stdin to TTY if redirected (supports curl | bash or bash < script.sh).
# exec bash -c "$(cat)" was previously used here but is unreliable: bash buffers
# ahead so $(cat) receives a truncated script, silently dropping scan functions.
if [[ ! -t 0 && -t 1 ]]; then
  exec < /dev/tty 2>/dev/null || :
fi

# Les deux lignes suivantes sont réécrites par build.sh (valeurs par défaut :
# script non assemblé → Bash seul) :
#   VERSION    : version affichée — tag exact, sinon `git describe --tags`
#                (<dernier-tag>-<n>-g<hash>), sinon le hash court.
#   BINARY_TAG : release dont try_go_binary télécharge le binaire Go — tag
#                exact, sinon dernier tag atteignable ; vide = Bash seul.
VERSION="dev"
BINARY_TAG=""
REPO_URL="https://github.com/D1nma/disk_check"
CACHE_DIR="${HOME}/.cache/disk-explorer/bin/${BINARY_TAG}"

# Arguments traduits pour le binaire Go (remplis par go_args_from_bash_args).
declare -a GO_ARGS=()
GO_NO_COLOR=0          # 1 si --no-color : exporter NO_COLOR=1 pour le binaire

# ================== CONFIGURATION PAR DÉFAUT ==================
readonly DEFAULT_REPORT_DIR="${HOME}/disk-reports"
readonly DEFAULT_TOP_COUNT=15
readonly DEFAULT_TOP_FILES_COUNT=20
readonly DEFAULT_TREE_DEPTH=3
readonly DEFAULT_MAX_DEPTH=-1  # -1 = illimité
readonly MAX_ALLOWED_DEPTH=1024
readonly MAX_ALLOWED_RESULTS=10000

readonly DEFAULT_EXCLUDED_DIRS=(
  "/proc" "/sys" "/dev" "/run" "/tmp" "/snap" "/boot" "/overlay"
)

readonly HEAVY_KNOWN_PATTERNS=(
  "node_modules" ".cache" ".gradle" "venv" "virtualenv" "__pycache__"
  "target" "build" "dist" ".npm" ".cargo" "overlay2" "containers/storage"
  "backup" "docker" "podman" "Steam" "wine"
)

# ================== VARIABLES ==================
REPORT_DIR="$DEFAULT_REPORT_DIR"
TOP_COUNT="$DEFAULT_TOP_COUNT"
TOP_FILES_COUNT="$DEFAULT_TOP_FILES_COUNT"
TREE_DEPTH="$DEFAULT_TREE_DEPTH"
MAX_DEPTH="$DEFAULT_MAX_DEPTH"

CURRENT_DIR_INPUT="$(pwd)"
CURRENT_DIR=""

SORT_MODE="size"          # size | mtime
FILE_SIZE_MODE="real"     # real | apparent
ANALYSIS_MODE="global" # partition | global
RUN_MODE="interactive"    # interactive | summary | report | tree
SELF_CHECK_ONLY=0
DEBUG_TUI=0

USE_DEFAULT_EXCLUDES=1
# Conforme no-color.org : toute variable NO_COLOR définie (même vide) désactive les couleurs.
# ${VAR+x} est portable dès Bash 3.x et sûr avec set -u.
if [[ -n "${NO_COLOR+x}" ]]; then
  NO_COLOR=1
else
  NO_COLOR=0
fi
NO_SPINNER=0
ENABLE_SPINNER=0
HAVE_NUMFMT=0

TEMP_ROOT=""
LAST_WARNING=""
SCAN_WARNING=""
PARTIAL_SCAN_DETECTED=0

PLATFORM=""
FIND_CMD="find"
SORT_CMD="sort"
HEAD_CMD="head"
DU_CMD="du"
NUMFMT_CMD="numfmt"
AWK_CMD="awk"

declare -a EXTRA_EXCLUDED_DIRS=()
declare -a EXCLUDED_DIRS=()
declare -a ACTIVE_EXCLUDED_DIRS=()
declare -a SUBDIR_PATHS=()
declare -a SUBDIR_DATA=()   # données brutes parallèles à SUBDIR_PATHS
declare -a SUBDIR_TYPES=()  # 'd' = répertoire, 'f' = fichier
TUI_CAPABLE=0
_NEEDS_REDRAW=0
CURSOR=0
SCROLL_OFFSET=0

# ================== EXÉCUTION DISTANTE (SSH) ==================
declare -a REMOTE_HOSTS=()   # hôtes passés via --remote-hosts
REMOTE_HOSTS_FILE=""         # fichier d'hôtes (--remote-hosts-file)
REMOTE_PATH="/"              # répertoire scanné sur chaque cible
REMOTE_REPORT_DIR="$(pwd)/remote-reports"  # dossier local pour les rapports
REMOTE_TIMEOUT=10            # ConnectTimeout SSH en secondes
declare -a REMOTE_SSH_OPTS=() # options SSH supplémentaires (--remote-ssh-opt)
declare -a REMOTE_ARGS=()     # arguments du script distant (remote_build_args)

# Chemin absolu du script courant ; vide si lancé via pipe (bash -s).
# Utilisé par remote_run_host pour streamer le script sur SSH.
_SCRIPT_SELF=""
if [[ -n "${BASH_SOURCE[0]:-}" ]]; then
  _self_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" 2>/dev/null && pwd)"
  _SCRIPT_SELF="${_self_dir}/$(basename -- "${BASH_SOURCE[0]}")"
  unset _self_dir
fi

RED='' GREEN='' YELLOW='' BLUE='' CYAN='' MAGENTA='' BOLD='' DIM='' NC=''

# ================== TRAPS ==================
trap cleanup EXIT
trap on_interrupt INT TERM

# ---------------------------------------------------------------------------
# try_go_binary ARGS...
#   Bootstrap : remplace le processus par le binaire Go de la release
#   BINARY_TAG (téléchargé et vérifié au premier lancement, puis en cache)
#   quand chaque argument a un équivalent Go. Sinon retourne, et main()
#   exécute l'implémentation Bash : pas de release (BINARY_TAG vide ou hors
#   vX.Y…), option Bash seule, --bash, ou téléchargement impossible.
# ---------------------------------------------------------------------------
try_go_binary() {
  # Permet de pointer explicitement vers un binaire local (ex. prototype Rust).
  if [[ -n "${DISK_EXPLORER_BIN:-}" && -x "${DISK_EXPLORER_BIN}" ]]; then
    go_args_from_bash_args "$@" || return 0
    (( GO_NO_COLOR )) && export NO_COLOR=1
    exec "${DISK_EXPLORER_BIN}" "${GO_ARGS[@]}"
  fi

  # Seuls les builds rattachés à une release publiée ont un binaire.
  [[ "$BINARY_TAG" =~ ^v[0-9] ]] || return 0

  # Le binaire (package flag) quitte en code 2 sur toute option inconnue :
  # ne l'exécuter qu'avec une traduction exacte des arguments du script.
  go_args_from_bash_args "$@" || return 0

  local binary="${CACHE_DIR}/disk-explorer"
  if [[ ! -x "$binary" ]]; then
    local os arch
    os=$(get_os)
    arch=$(get_arch)
    if ! download_binary "$os" "$arch" "$binary" 2>&1 || [[ ! -x "$binary" ]]; then
      printf "Info: téléchargement échoué, utilisation du mode bash\n" >&2
      return 0
    fi
  fi

  if (( GO_NO_COLOR )); then
    export NO_COLOR=1
  fi
  exec "$binary" "${GO_ARGS[@]}"
}

# ---------------------------------------------------------------------------
# go_args_from_bash_args ARGS...
#   Traduit les arguments du script vers la CLI du binaire Go. Remplit
#   GO_ARGS et GO_NO_COLOR, sans autre effet de bord ; retourne 0 si chaque
#   argument a un équivalent exact côté Go, 1 sinon (rester en Bash).
#
#   Traduits : --path DIR et PATH (→ positionnel final, après --), --mode,
#              --exclude (relatif → préfixé par le chemin scanné, comme
#              prepare_exclusions), --summary/--report/--tree (le dernier
#              l'emporte, comme parse_args), --interactive (→ TUI, défaut Go),
#              --tree-depth, --report-dir, --top-count N (→ --top N),
#              --sort size et --file-size real (défauts Go → retirés),
#              --no-color (→ GO_NO_COLOR=1), --no-spinner (retiré), --version.
#   Bash seul : --remote*, --self-check, --sort mtime, --file-size apparent,
#              --max-depth, --top-files, --no-default-excludes, --debug-tui,
#              --bash, -h/--help (aide des options Bash), option inconnue,
#              forme --opt=valeur (refusée par parse_args).
#   Une valeur que parse_args refuserait renvoie aussi 1, pour que l'erreur
#   affichée reste celle du script.
# ---------------------------------------------------------------------------
go_args_from_bash_args() {
  GO_ARGS=()
  GO_NO_COLOR=0

  local run_mode="" mode="" top="" tree_depth="" report_dir=""
  local path="" path_set=0 positional_used=0 want_version=0
  local -a excludes=()

  while (( $# > 0 )); do
    case "$1" in
      --path|--mode|--exclude|--tree-depth|--top-count|--report-dir|--sort|--file-size)
        # Valeur manquante : parse_args affichera l'erreur.
        (( $# >= 2 )) || return 1
        ;;&  # continue vers la branche propre à l'option
      --path)
        path="$2"; path_set=1; shift ;;
      --mode)
        [[ "$2" == partition || "$2" == global ]] || return 1
        mode="$2"; shift ;;
      --exclude)
        # Globs refusés par prepare_exclusions ; vide = erreur côté Go.
        [[ -n "$2" ]] && ! contains_glob_meta "$2" || return 1
        excludes+=("$2"); shift ;;
      --tree-depth)
        _go_uint_le "$2" "$MAX_ALLOWED_DEPTH" || return 1
        tree_depth="$2"; shift ;;
      --top-count)
        _go_uint_le "$2" "$MAX_ALLOWED_RESULTS" || return 1
        top="$2"; shift ;;
      --report-dir)
        [[ -n "$2" ]] || return 1
        report_dir="$2"; shift ;;
      --sort)
        [[ "$2" == size ]] || return 1       # le binaire trie par taille
        shift ;;
      --file-size)
        [[ "$2" == real ]] || return 1       # le binaire mesure les blocs alloués
        shift ;;
      --summary|--report|--tree)
        run_mode="$1" ;;
      --interactive)
        run_mode="" ;;
      --no-color)
        GO_NO_COLOR=1 ;;
      --no-spinner)
        ;;
      --version)
        want_version=1 ;;
      --)
        shift
        while (( $# > 0 )); do
          (( positional_used == 0 )) || return 1
          path="$1"; path_set=1; positional_used=1
          shift
        done
        break ;;
      --remote|--remote-*|--self-check|--max-depth|--top-files|--no-default-excludes|--debug-tui|--bash|-h|--help)
        return 1 ;;  # sans équivalent Go : implémentation Bash
      -*)
        return 1 ;;  # option inconnue : parse_args la refusera
      *)
        (( positional_used == 0 )) || return 1
        path="$1"; path_set=1; positional_used=1 ;;
    esac
    shift
  done

  # Chemin vide : accepté par parse_args, refusé par prepare_current_dir.
  if (( path_set )) && [[ -z "$path" ]]; then
    return 1
  fi

  [[ -n "$mode" ]] && GO_ARGS+=(--mode "$mode")
  local e
  for e in "${excludes[@]}"; do
    # Le binaire résout un chemin relatif depuis le répertoire courant,
    # prepare_exclusions depuis le dossier scanné.
    if [[ "$e" != /* ]] && (( path_set )); then
      e="${path%/}/$e"
    fi
    GO_ARGS+=(--exclude "$e")
  done
  [[ -n "$run_mode" ]] && GO_ARGS+=("$run_mode")
  [[ -n "$tree_depth" ]] && GO_ARGS+=(--tree-depth "$tree_depth")
  [[ -n "$top" ]] && GO_ARGS+=(--top "$top")
  [[ -n "$report_dir" ]] && GO_ARGS+=(--report-dir "$report_dir")
  (( want_version )) && GO_ARGS+=(--version)
  # « -- » : le chemin est passé tel quel même s'il commence par « - ».
  (( path_set )) && GO_ARGS+=(-- "$path")
  return 0
}

# _go_uint_le VALUE MAX
#   VALUE est un entier décimal canonique compris entre 0 et MAX. Les zéros de
#   tête sont refusés : flag.Int (base 0) lirait « 010 » en octal.
_go_uint_le() {
  [[ "$1" =~ ^(0|[1-9][0-9]{0,8})$ ]] && (( $1 <= $2 ))
}

download_binary() {
    local os=$1 arch=$2 target=$3
    local name="disk-explorer-${os}-${arch}"
    local url="${REPO_URL}/releases/download/${BINARY_TAG}/${name}"
    local sums_url="${REPO_URL}/releases/download/${BINARY_TAG}/SHA256SUMS"
    local tmp="${target}.tmp"

    mkdir -p "$(dirname "$target")"

    printf "Téléchargement de disk-explorer %s (%s/%s)...\n" "$BINARY_TAG" "$os" "$arch" >&2

    if command -v curl >/dev/null 2>&1; then
        curl -#SLf "$url" -o "$tmp" 2>&1 || { rm -f "$tmp"; return 1; }
    elif command -v wget >/dev/null 2>&1; then
        wget --show-progress -q "$url" -O "$tmp" 2>&1 || { rm -f "$tmp"; return 1; }
    else
        printf "Erreur: curl ou wget requis\n" >&2
        return 1
    fi

    # SHA256 verification
    local sha_cmd=""
    command -v sha256sum >/dev/null 2>&1 && sha_cmd="sha256sum"
    command -v shasum    >/dev/null 2>&1 && [[ -z "$sha_cmd" ]] && sha_cmd="shasum -a 256"
    if [[ -n "$sha_cmd" ]]; then
        local sums_file="${target}.sha256sums"
        local expected actual
        local fetched=0
        if command -v curl >/dev/null 2>&1; then
            curl -SLf "$sums_url" -o "$sums_file" 2>/dev/null && fetched=1
        else
            wget -q "$sums_url" -O "$sums_file" 2>/dev/null && fetched=1
        fi
        if (( ! fetched )); then
            rm -f "$tmp" "$sums_file"
            printf "Erreur: impossible de récupérer SHA256SUMS pour %s\n" "$name" >&2
            return 1
        fi
        expected=$(awk -v n="$name" '$2 == n {print $1}' "$sums_file")
        if [[ -z "$expected" ]]; then
            rm -f "$tmp" "$sums_file"
            printf "Erreur: aucune somme SHA256 pour %s\n" "$name" >&2
            return 1
        fi
        actual=$($sha_cmd "$tmp" | awk '{print $1}')
        rm -f "$sums_file"
        if [[ "$actual" != "$expected" ]]; then
            rm -f "$tmp"
            printf "Erreur: checksum SHA256 invalide pour %s\n" "$name" >&2
            return 1
        fi
        printf "Checksum OK\n" >&2
    fi

    mv "$tmp" "$target"
    chmod +x "$target"
}

init_colors() {
  if [[ "$NO_COLOR" -eq 0 && -t 1 ]]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[1;33m'
    BLUE='\033[0;34m'
    CYAN='\033[0;36m'
    MAGENTA='\033[0;35m'
    BOLD='\033[1m'
    DIM='\033[2m'
    NC='\033[0m'
  fi
}

init_runtime_flags() {
  if [[ -t 1 && "$NO_SPINNER" -eq 0 ]]; then
    ENABLE_SPINNER=1
  else
    ENABLE_SPINNER=0
  fi

  if [[ "$RUN_MODE" == "interactive" && ( ! -t 0 || ! -t 1 ) ]]; then
    RUN_MODE="summary"
    ENABLE_SPINNER=0
  fi
}

init_numfmt_support() {
  command -v "$NUMFMT_CMD" >/dev/null 2>&1 && HAVE_NUMFMT=1 || HAVE_NUMFMT=0
}

check_runtime_requirements() {
  (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )) || die "Bash >= 4.4 requis"

  local required_cmd
  # numfmt est optionnel : human_size() utilise un fallback awk si absent (voir HAVE_NUMFMT).
  local -a required_cmds=(awk "$FIND_CMD" "$SORT_CMD" "$HEAD_CMD" "$DU_CMD" date mktemp df tail)
  local -a missing_cmds=()
  for required_cmd in "${required_cmds[@]}"; do
    command -v "$required_cmd" >/dev/null 2>&1 || missing_cmds+=("$required_cmd")
  done

  if ((${#missing_cmds[@]} > 0)); then
    local os_id missing
    os_id="$(detect_os_id)"
    printf -v missing '%s ' "${missing_cmds[@]}"
    missing="${missing% }"
    # Sortie volontairement explicite pour réduire le temps de diagnostic.
    echo "Erreur: commandes manquantes: $missing" >&2
    echo "Suggestion d'installation ($os_id): $(install_hint "$os_id" "${missing_cmds[@]}")" >&2
    exit 1
  fi

  local req_dir
  req_dir=$(mktemp -d "${TMPDIR:-/tmp}/disk-explorer.req.XXXXXX") || die "impossible de vérifier les prérequis runtime"
  "$FIND_CMD" "$req_dir" -maxdepth 0 -printf '' >/dev/null 2>&1 || { rm -rf -- "$req_dir"; die "GNU find avec -printf requis"; }
  printf '%b' 'a\0' | "$SORT_CMD" -z >/dev/null 2>&1 || { rm -rf -- "$req_dir"; die "GNU sort avec -z requis"; }
  printf '%b' 'a\0' | "$HEAD_CMD" -z -n 1 >/dev/null 2>&1 || { rm -rf -- "$req_dir"; die "GNU head avec -z requis"; }
  "$DU_CMD" -0 --max-depth=0 "$req_dir" >/dev/null 2>&1 || { rm -rf -- "$req_dir"; die "GNU du avec -0 requis"; }
  {
    if [[ "$PLATFORM" == "macos" ]]; then
      date -r 0 '+%Y-%m-%d %H:%M' >/dev/null 2>&1
    else
      date -d '@0' '+%Y-%m-%d %H:%M' >/dev/null 2>&1
    fi
  } || { rm -rf -- "$req_dir"; die "date: support epoch non disponible"; }
  rm -rf -- "$req_dir"
}

resolve_gnu_tools_macos() {
  local -a missing_tools=()
  local -a brew_pkgs=()

  _try_gnu_tool() {
    local var="$1" gnu_name="$2" pkg="$3"
    if command -v "$gnu_name" >/dev/null 2>&1; then
      printf -v "$var" '%s' "$gnu_name"
    elif command -v "${gnu_name#g}" >/dev/null 2>&1 && \
         "${gnu_name#g}" --version 2>&1 | grep -q GNU; then
      printf -v "$var" '%s' "${gnu_name#g}"
    else
      missing_tools+=("$gnu_name")
      brew_pkgs+=("$pkg")
    fi
  }

  _try_gnu_tool FIND_CMD  gfind   findutils
  _try_gnu_tool SORT_CMD  gsort   coreutils
  _try_gnu_tool HEAD_CMD  ghead   coreutils
  _try_gnu_tool DU_CMD    gdu     coreutils
  _try_gnu_tool NUMFMT_CMD gnumfmt coreutils
  _try_gnu_tool AWK_CMD   gawk    gawk

  unset -f _try_gnu_tool

  if (( ${#missing_tools[@]} == 0 )); then
    return 0
  fi

  # Dedupliquer les paquets
  local -A _seen=()
  local -a unique_pkgs=()
  local p
  for p in "${brew_pkgs[@]}"; do
    if [[ -z "${_seen[$p]+x}" ]]; then
      _seen[$p]=1
      unique_pkgs+=("$p")
    fi
  done

  local missing_str
  printf -v missing_str '%s ' "${missing_tools[@]}"
  missing_str="${missing_str% }"

  if ! command -v brew >/dev/null 2>&1; then
    printf 'Erreur: outils GNU manquants: %s\n' "$missing_str" >&2
    printf 'Homebrew requis. Installez-le depuis https://brew.sh puis relancez.\n' >&2
    exit 1
  fi

  if [[ ! -t 0 || ! -t 1 ]]; then
    printf 'Erreur: outils GNU manquants: %s\n' "$missing_str" >&2
    printf 'Installez-les manuellement: brew install %s\n' "${unique_pkgs[*]}" >&2
    exit 1
  fi

  printf 'Outils GNU requis manquants: %s\n' "$missing_str" >&2
  printf 'Installation via Homebrew: brew install %s\n' "${unique_pkgs[*]}" >&2
  local answer
  read -r -p "Installer maintenant ? [o/N] " answer
  if [[ "${answer,,}" != "o" ]]; then
    printf 'Installation annulee.\n' >&2
    exit 1
  fi

  HOMEBREW_NO_AUTO_UPDATE=1 brew install "${unique_pkgs[@]}" || die "echec de l'installation Homebrew"

  # Re-verifier apres install
  local tool
  for tool in "${missing_tools[@]}"; do
    command -v "$tool" >/dev/null 2>&1 || die "outil toujours manquant apres install: $tool"
  done

  # Reappel pour fixer les variables CMD
  resolve_gnu_tools_macos
}

usage() {
  cat <<'EOF2'
Usage:
  disk-explorer.sh [OPTIONS] [PATH]

Options:
  --path DIR                Dossier de départ
  --mode MODE               partition | global
  --sort MODE               size | mtime
  --file-size MODE          real | apparent
  --top-count N             Nombre de sous-dossiers affichés
  --top-files N             Nombre de fichiers affichés
  --max-depth N             Profondeur max du scan récursif des fichiers
                            (0 = seulement le dossier courant, 1 = + sous-dossiers directs…)
                            (-1 = illimité)
                            Note : s'applique aux fichiers, pas à la vue sous-dossiers.
                            Maximum accepté : 1024
  --report                  Génère un rapport texte puis quitte
  --summary                 Affiche un résumé puis quitte
  --tree                    Affiche une vue arborescente type TreeSize puis quitte
  --tree-depth N            Profondeur max de la vue arborescente (--tree)
  --self-check              Vérifie la compatibilité runtime puis quitte
  --interactive             Force le mode interactif (si TTY disponible)
  --report-dir DIR          Dossier de sortie des rapports
  --exclude PATH            Ajoute une exclusion (répétable)
  --no-default-excludes     N'utilise pas les exclusions par défaut
  --no-color                Désactive les couleurs
  --no-spinner              Désactive le spinner
  --bash                    Force l'utilisation de l'implémentation Bash
  --version                 Affiche la version puis quitte
  -h, --help                Aide

Mode Remote SSH (--remote) :
  --remote                  Lance le scan sur des machines distantes via SSH
  --remote-hosts HÔTES      Hôtes cibles, séparés par des virgules
                            Exemples: user@host1,host2  ou  root@10.0.0.1
                            (répétable : --remote-hosts h1 --remote-hosts h2)
  --remote-hosts-file FILE  Fichier texte, un hôte par ligne (# = commentaire)
  --remote-path DIR         Répertoire à scanner sur chaque machine (défaut: /)
  --remote-report-dir DIR   Dossier local où stocker les rapports (défaut: ./remote-reports)
  --remote-timeout N        ConnectTimeout SSH en secondes (défaut: 10)
  --remote-ssh-opt OPT      Option SSH brute passée à ssh(1), répétable
                            Exemples: -i ~/.ssh/id_ed25519  -p 2222

Remarques:
  - Construit depuis une release, le script exécute le binaire Go de cette
    release (téléchargé et vérifié au premier lancement) quand toutes les
    options ont un équivalent Go. --remote*, --self-check, --sort mtime,
    --file-size apparent, --max-depth, --top-files, --no-default-excludes
    et --bash gardent l'implémentation Bash.
  - Le mode PARTITION/CENTREON reste sur le même filesystem.
  - Le tri mtime des sous-dossiers repose sur la date du dossier lui-même,
    pas sur l'activité récursive de tout son contenu.
  - Le mode real/apparent concerne les fichiers ; la vue sous-dossiers repose
    toujours sur l'occupation disque remontée par du.
  - Ce script supporte GNU/Linux et macOS (GNU findutils, coreutils et Bash >= 4.4).
  - Sur macOS, les outils GNU sont installés automatiquement via Homebrew si nécessaire.
  - Les exclusions utilisateur sont traitées comme des chemins littéraux :
    les métacaractères de glob (* ? [ ]) sont refusés.
  - Le mode --remote nécessite une authentification SSH par clé (BatchMode=yes).
    Chaque machine distante doit avoir Bash >= 4.4 et les GNU coreutils installés.
    Les exclusions locales (--exclude) ne sont pas propagées aux machines distantes.
EOF2
}

parse_args() {
  local positional_path_used=0

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --path)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --path"
        CURRENT_DIR_INPUT="$1"
        ;;
      --mode)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --mode"
        case "$1" in
          partition|global) ANALYSIS_MODE="$1" ;;
          *) die "--mode doit valoir partition ou global" ;;
        esac
        ;;
      --sort)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --sort"
        case "$1" in
          size|mtime) SORT_MODE="$1" ;;
          *) die "--sort doit valoir size ou mtime" ;;
        esac
        ;;
      --file-size)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --file-size"
        case "$1" in
          real|apparent) FILE_SIZE_MODE="$1" ;;
          *) die "--file-size doit valoir real ou apparent" ;;
        esac
        ;;
      --top-count)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --top-count"
        is_non_negative_int "$1" || die "--top-count doit être un entier >= 0"
        (( $1 <= MAX_ALLOWED_RESULTS )) || die "--top-count doit être <= ${MAX_ALLOWED_RESULTS}"
        TOP_COUNT="$1"
        ;;
      --top-files)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --top-files"
        is_non_negative_int "$1" || die "--top-files doit être un entier >= 0"
        (( $1 <= MAX_ALLOWED_RESULTS )) || die "--top-files doit être <= ${MAX_ALLOWED_RESULTS}"
        TOP_FILES_COUNT="$1"
        ;;
      --max-depth)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --max-depth"
        is_integer "$1" || die "--max-depth doit être un entier"
        (( "$1" >= -1 )) || die "--max-depth doit être >= -1"
        (( "$1" <= MAX_ALLOWED_DEPTH )) || die "--max-depth doit être <= ${MAX_ALLOWED_DEPTH}"
        MAX_DEPTH="$1"
        ;;
      --report)
        RUN_MODE="report"
        ;;
      --summary)
        RUN_MODE="summary"
        ;;
      --tree)
        RUN_MODE="tree"
        ;;
      --tree-depth)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --tree-depth"
        is_non_negative_int "$1" || die "--tree-depth doit être un entier >= 0"
        (( "$1" <= MAX_ALLOWED_DEPTH )) || die "--tree-depth doit être <= ${MAX_ALLOWED_DEPTH}"
        TREE_DEPTH="$1"
        ;;
      --self-check)
        SELF_CHECK_ONLY=1
        ;;
      --debug-tui)
        DEBUG_TUI=1
        ;;
      --interactive)
        RUN_MODE="interactive"
        ;;
      --report-dir)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --report-dir"
        REPORT_DIR="$1"
        ;;
      --exclude)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --exclude"
        EXTRA_EXCLUDED_DIRS+=("$1")
        ;;
      --no-default-excludes)
        USE_DEFAULT_EXCLUDES=0
        ;;
      --no-color)
        NO_COLOR=1
        ;;
      --no-spinner)
        NO_SPINNER=1
        ;;
      --bash)
        # Ignoré ici, déjà traité par le shim try_go_binary
        ;;
      --version)
        # Traduit tel quel pour le binaire Go ; même sortie en Bash.
        printf 'disk-explorer %s\n' "$VERSION"
        exit 0
        ;;
      --remote)
        RUN_MODE="remote"
        ;;
      --remote-hosts)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --remote-hosts"
        IFS=',' read -r -a _rh <<< "$1"
        local _h
        for _h in "${_rh[@]}"; do
          _h="${_h#"${_h%%[! ]*}"}"   # ltrim espaces
          _h="${_h%"${_h##*[! ]}"}"   # rtrim espaces
          [[ -n "$_h" ]] && REMOTE_HOSTS+=("$_h")
        done
        unset _rh _h
        ;;
      --remote-hosts-file)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --remote-hosts-file"
        REMOTE_HOSTS_FILE="$1"
        ;;
      --remote-path)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --remote-path"
        REMOTE_PATH="$1"
        ;;
      --remote-report-dir)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --remote-report-dir"
        REMOTE_REPORT_DIR="$1"
        ;;
      --remote-timeout)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --remote-timeout"
        is_non_negative_int "$1" || die "--remote-timeout doit être un entier >= 0"
        REMOTE_TIMEOUT="$1"
        ;;
      --remote-ssh-opt)
        shift
        [[ $# -gt 0 ]] || die "argument manquant pour --remote-ssh-opt"
        REMOTE_SSH_OPTS+=("$1")
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      --)
        shift
        # Convention POSIX : tout ce qui suit -- est positionnel, pas une option.
        while [[ $# -gt 0 ]]; do
          if (( positional_path_used == 0 )); then
            CURRENT_DIR_INPUT="$1"
            positional_path_used=1
          else
            die "trop d'arguments positionnels"
          fi
          shift
        done
        break
        ;;
      -*)
        die "option inconnue : $1"
        ;;
      *)
        if (( positional_path_used == 0 )); then
          CURRENT_DIR_INPUT="$1"
          positional_path_used=1
        else
          die "trop d'arguments positionnels"
        fi
        ;;
    esac
    shift
  done
}

main() {
  parse_args "$@"
  detect_platform
  if [[ "$PLATFORM" == "macos" ]]; then
    resolve_gnu_tools_macos
  fi
  init_numfmt_support

  if [[ "$SELF_CHECK_ONLY" -eq 1 ]]; then
    # Mode preflight: ne touche ni au scan ni à la navigation interactive.
    self_check_report
    return $?
  fi

  if [[ "$RUN_MODE" == "remote" ]]; then
    # Mode remote : orchestration SSH pure, pas de scan local.
    # On n'appelle ni check_runtime_requirements ni prepare_current_dir.
    init_colors
    remote_run_all
    return $?
  fi

  check_runtime_requirements

  # Export critical variables
  export AWK_CMD FIND_CMD SORT_CMD HEAD_CMD DU_CMD NUMFMT_CMD PLATFORM VERSION DEBUG_TUI TEMP_ROOT
  if [[ "${DEBUG_TUI:-0}" -eq 1 ]]; then
    # Check TTY without redirection to avoid false negatives in log
    local t0 t1
    [[ -t 0 ]] && t0=Yes || t0=No
    [[ -t 1 ]] && t1=Yes || t1=No
    printf "[DEBUG] main() starting at %s\n" "$(date)" > ~/disk-explorer.debug
    printf "[DEBUG] VERSION: %s\n" "$VERSION" >> ~/disk-explorer.debug
    printf "[DEBUG] PWD: %s\n" "$(pwd)" >> ~/disk-explorer.debug
    printf "[DEBUG] AWK_CMD: %s\n" "$AWK_CMD" >> ~/disk-explorer.debug
    printf "[DEBUG] RUN_MODE: %s\n" "$RUN_MODE" >> ~/disk-explorer.debug
    printf "[DEBUG] TTY 0: %s, TTY 1: %s\n" "$t0" "$t1" >> ~/disk-explorer.debug
  fi

  prepare_current_dir
  prepare_exclusions
  init_temp_root
  init_colors
  init_runtime_flags

  local run_rc=0

  case "$RUN_MODE" in
    interactive)
      navigate
      ;;
    summary)
      print_summary || run_rc=$?
      if (( run_rc != 0 )); then
        return "$run_rc"
      fi
      if (( PARTIAL_SCAN_DETECTED != 0 )); then
        return 2
      fi
      return 0
      ;;
    report)
      generate_report_file || run_rc=$?
      if (( run_rc != 0 )); then
        return "$run_rc"
      fi
      echo "$LAST_WARNING"
      if (( PARTIAL_SCAN_DETECTED != 0 )); then
        return 2
      fi
      return 0
      ;;
    tree)
      print_tree_view || run_rc=$?
      if (( run_rc != 0 )); then
        return "$run_rc"
      fi
      return 0
      ;;
    *)
      die "mode d'exécution invalide"
      ;;
  esac
}

# :-  : BASH_SOURCE[0] is unset/empty when piped to bash (curl … | bash), set -u requires default.
if [[ "${BASH_SOURCE[0]:-}" == "${0}" || -z "${BASH_SOURCE[0]:-}" ]]; then
  try_go_binary "$@"
  main "$@"
fi
