# === MODULE: remote ===
# Exécution à distance via SSH : envoie disk-explorer en mode --summary sur N
# machines en parallèle et enregistre un rapport texte par machine en local.
#
# Prérequis côté orchestrateur (machine locale) :
#   - ssh disponible dans le PATH
#   - authentification par clé SSH configurée (BatchMode=yes — pas de prompt)
#   - le script doit être lancé depuis un fichier (pas via pipe/bash -s)
#
# Prérequis côté cible (machine distante) :
#   - Bash >= 4.4
#   - GNU find, sort, head, du (même dépendances que le mode local)
#
# Options de scan propagées vers chaque cible :
#   --mode, --sort, --top-count, --top-files, --max-depth
#   (+ --bash : la cible exécute toujours l'implémentation Bash, voir
#   remote_build_args)
#
# Options NON propagées :
#   --exclude, --no-default-excludes  (chemins locaux sans sens à distance)
#   options interactives / TUI

# ---------------------------------------------------------------------------
# remote_resolve_hosts
#   Fusionne REMOTE_HOSTS (--remote-hosts) et REMOTE_HOSTS_FILE dans le
#   tableau global REMOTE_HOSTS. Ignore les lignes vides et les commentaires.
# ---------------------------------------------------------------------------
remote_resolve_hosts() {
  if [[ -n "$REMOTE_HOSTS_FILE" ]]; then
    [[ -f "$REMOTE_HOSTS_FILE" ]] \
      || die "fichier d'hôtes introuvable : $REMOTE_HOSTS_FILE"
    local line
    while IFS= read -r line || [[ -n "$line" ]]; do
      line="${line%%#*}"                   # retirer commentaires inline
      line="${line#"${line%%[! ]*}"}"      # ltrim espaces
      line="${line%"${line##*[! ]}"}"      # rtrim espaces
      [[ -z "$line" ]] && continue
      REMOTE_HOSTS+=("$line")
    done < "$REMOTE_HOSTS_FILE"
  fi

  (( ${#REMOTE_HOSTS[@]} > 0 )) \
    || die "aucun hôte spécifié — utilisez --remote-hosts ou --remote-hosts-file"
}

# ---------------------------------------------------------------------------
# remote_validate_host HOST
#   Refuse les noms d'hôtes contenant des métacaractères shell susceptibles
#   de causer une injection de commande.
#   Format accepté : [user@]hostname[:port] — alphanum, tirets, points, @,
#   port numérique optionnel. Ne doit pas commencer par '-' (sinon ssh
#   interpréterait le nom comme une option).
#   Note : les adresses IPv6 littérales ex. [::1] ne sont pas supportées
#   directement ; utiliser --remote-ssh-opt "-o Hostname=::1" à la place.
#
#   Attention regex : en POSIX ERE, \] ferme la classe de caractères — éviter
#   d'inclure '[' et ']' via \[\] ; mettre '-' en fin de classe.
# ---------------------------------------------------------------------------
remote_validate_host() {
  local host="$1"
  [[ -z "$host" ]] && die "hôte vide dans la liste"
  [[ "$host" != -* ]] \
    || die "hôte invalide (ne doit pas commencer par '-') : '$host'"
  [[ "$host" =~ ^[a-zA-Z0-9._@-]+(:[0-9]+)?$ ]] \
    || die "hôte invalide (caractères non autorisés) : '$host'"
}

# ---------------------------------------------------------------------------
# remote_build_args
#   Remplit REMOTE_ARGS : arguments passés au script pipé sur chaque cible.
#
#   --bash en tête : sans lui, le script distant passerait par try_go_binary
#   et pourrait exécuter le binaire Go de la cible (cache, réseau), dont la
#   sortie et les codes de retour ne suivent pas le contrat lu par
#   remote_run_all (rapport --summary Bash ; 0 = OK, 2 = scan partiel). Un
#   binaire qui refuserait une option quitterait en 2, et un rapport vide
#   serait compté « OK (partiel) ». Forcer le Bash rend le résultat identique
#   sur toutes les cibles.
# ---------------------------------------------------------------------------
remote_build_args() {
  REMOTE_ARGS=(
    --bash
    --path        "$REMOTE_PATH"
    --summary
    --no-color
    --no-spinner
    --mode        "$ANALYSIS_MODE"
    --sort        "$SORT_MODE"
    --top-count   "$TOP_COUNT"
    --top-files   "$TOP_FILES_COUNT"
    --max-depth   "$MAX_DEPTH"
  )
}

# ---------------------------------------------------------------------------
# remote_run_host HOST OUT_FILE ERR_FILE STATUS_FILE
#   Streame le script courant via SSH sur HOST en mode --summary non interactif.
#   Redirige stdout → OUT_FILE, stderr → ERR_FILE.
#   Écrit le code de retour ssh(1) dans STATUS_FILE (0/1/2/255).
#
#   Code de retour distant :
#     0 = succès complet
#     2 = scan partiel (PARTIAL_SCAN_DETECTED) — rapport quand même valide
#     autres = erreur (connexion, dépendances manquantes…)
#
#   Conçu pour être appelé en arrière-plan (&).
# ---------------------------------------------------------------------------
remote_run_host() {
  local host="$1" out_file="$2" err_file="$3" status_file="$4"

  # host:port -> destination "host" + option -p port (le port suit le dernier ':' après '@')
  local target="$host" port="" hostpart="${host##*@}"
  if [[ "$hostpart" == *:* ]]; then
    port="${hostpart##*:}"
    target="${host%:"$port"}"
  fi

  local -a ssh_opts=(
    -o "ConnectTimeout=${REMOTE_TIMEOUT}"
    -o "BatchMode=yes"
    -o "StrictHostKeyChecking=accept-new"
  )
  [[ -n "$port" ]] && ssh_opts+=(-p "$port")
  (( ${#REMOTE_SSH_OPTS[@]} > 0 )) && ssh_opts+=("${REMOTE_SSH_OPTS[@]}")

  remote_build_args

  local remote_cmd="bash -s --"
  local arg
  for arg in "${REMOTE_ARGS[@]}"; do
    remote_cmd+=" $(printf '%q' "$arg")"
  done

  local rc=0
  # Le script est pipé via stdin ; bash -s passe les arguments suivant "--"
  # comme $@ au script distant (évite une copie temporaire avec scp).
  # remote_cmd est échappé de manière sûre pour l'évaluation par le shell distant.
  ssh "${ssh_opts[@]}" "$target" "$remote_cmd" \
    < "$_SCRIPT_SELF" \
    > "$out_file"     \
    2> "$err_file"    \
    || rc=$?

  printf '%d' "$rc" > "$status_file"
}

# Contenu d'un rapport distant : sortie de l'hôte, ou description de l'erreur SSH.
remote_report_content() {
  local kind="$1" source="$2" host="${3:-}" rc="${4:-}"
  if [[ "$kind" == Error ]]; then
    printf 'ERREUR SSH — hôte : %s — code retour : %d\n' "$host" "$rc"
    printf 'Script transmis   : %s\n' "$_SCRIPT_SELF"
    printf '%s\n' '--- STDERR ---'
    cat "$source" 2>/dev/null || true
  else
    cat -- "$source"
  fi
}

# Copie sans lien physique. noclobber crée la cible avec O_EXCL : elle n'écrase
# jamais un fichier existant. Retour : 0 = publié, 10 = cible non créée,
# 20 = cible créée mais copie échouée (la copie partielle est supprimée).
remote_copy_noclobber() {
  (
    set -o noclobber
    umask 077
    status=10
    {
      if cat -- "$1"; then
        status=0
      else
        status=20
      fi
      exit "$status"
    } 2>/dev/null > "$2"
    exit "$status"
  )
  local rc=$?
  if (( rc == 20 )); then
    rm -f -- "$2"
  fi
  return "$rc"
}

# ---------------------------------------------------------------------------
# remote_publish_report KIND SAFE_HOST TIMESTAMP SOURCE [HOST RC]
#   Écrit le contenu dans un fichier de staging, puis le publie sous un nom
#   libre et affiche ce nom. L'horodatage n'a qu'une résolution d'une seconde,
#   et deux hôtes distincts peuvent donner le même nom sûr (h1:22 et h1@22).
#   Publication par lien physique, sinon par copie exclusive (vfat, exFAT,
#   certains montages SMB/NFS). Si tout échoue, le rapport reste dans le
#   fichier de staging et un avertissement indique son chemin.
# ---------------------------------------------------------------------------
remote_publish_report() {
  local kind="$1" safe_host="$2" ts="$3"
  shift 3
  local staged candidate n=1 copy_rc backup=""
  local prefix="${kind}_${safe_host}_${ts}"

  if ! staged=$(mktemp -- "${REMOTE_REPORT_DIR}/.${prefix}.stage.XXXXXX" 2>/dev/null); then
    if ! staged=$(mktemp "${TMPDIR:-/tmp}/.${prefix}.stage.XXXXXX" 2>/dev/null); then
      printf 'ATTENTION : impossible de sauvegarder le rapport de %s. Contenu :\n' "$safe_host" >&2
      remote_report_content "$kind" "$@" >&2
      printf '%s' "(non enregistré)"
      return 0
    fi
  fi

  if ! remote_report_content "$kind" "$@" > "$staged" 2>/dev/null; then
    # Disque plein ou dossier inutilisable : essayer de sauver le contenu ailleurs.
    rm -f -- "$staged"
    if backup=$(mktemp "${TMPDIR:-/tmp}/.${prefix}.stage.XXXXXX" 2>/dev/null) \
       && remote_report_content "$kind" "$@" > "$backup" 2>/dev/null; then
      staged="$backup"
    else
      [[ -n "$backup" ]] && rm -f -- "$backup"
      printf 'ATTENTION : impossible de sauvegarder le rapport de %s. Contenu :\n' "$safe_host" >&2
      remote_report_content "$kind" "$@" >&2
      printf '%s' "(non enregistré)"
      return 0
    fi
  fi

  while (( n <= 100 )); do
    if (( n == 1 )); then
      candidate="${REMOTE_REPORT_DIR}/${prefix}_${staged##*.}.txt"
    else
      candidate="${REMOTE_REPORT_DIR}/${prefix}_${staged##*.}-${n}.txt"
    fi

    if [[ ! -e "$candidate" && ! -L "$candidate" ]]; then
      # ln échoue si candidate existe : jamais d'écrasement, même en concurrence.
      if ln -- "$staged" "$candidate" 2>/dev/null; then
        rm -f -- "$staged"
        printf '%s' "$candidate"
        return 0
      fi
      # Système de fichiers sans liens physiques : réservation exclusive.
      if [[ ! -e "$candidate" && ! -L "$candidate" ]]; then
        copy_rc=0
        remote_copy_noclobber "$staged" "$candidate" || copy_rc=$?
        if (( copy_rc == 0 )); then
          rm -f -- "$staged"
          printf '%s' "$candidate"
          return 0
        fi
        if (( copy_rc != 10 )) || [[ ! -e "$candidate" && ! -L "$candidate" ]]; then
          break
        fi
      fi
    fi
    n=$((n + 1))
  done

  printf 'ATTENTION : impossible de publier le rapport de %s ; contenu conservé dans %s\n' "$safe_host" "$staged" >&2
  printf '%s' "$staged"
}

# ---------------------------------------------------------------------------
# remote_run_all
#   Point d'entrée du mode --remote :
#     1. Résout et valide la liste d'hôtes
#     2. Lance remote_run_host en arrière-plan pour chaque hôte
#     3. Attend la fin de tous les jobs
#     4. Pour chaque hôte : génère Report_<host>_<ts>.txt (succès)
#                           ou    Error_<host>_<ts>.txt   (échec, contient stderr)
#     5. Affiche un tableau récapitulatif avec statut et chemin du rapport
#
#   Code de sortie :
#     0 — tous les hôtes ont retourné 0 ou 2 (succès / scan partiel)
#     1 — au moins un hôte en erreur
# ---------------------------------------------------------------------------
remote_run_all() {
  command -v ssh >/dev/null 2>&1 \
    || die "commande 'ssh' introuvable — requise pour le mode --remote"

  [[ -f "$_SCRIPT_SELF" ]] \
    || die "impossible de localiser le script sur le disque local." \
           " Le mode --remote ne fonctionne pas si le script est exécuté via pipe (bash -s)."

  remote_resolve_hosts

  mkdir -p -- "$REMOTE_REPORT_DIR" \
    || die "impossible de créer le dossier de rapports : $REMOTE_REPORT_DIR"

  local timestamp total
  timestamp=$(date '+%Y-%m-%d_%H-%M-%S')
  total=${#REMOTE_HOSTS[@]}

  local -a pids=() out_files=() err_files=() status_files=() ordered_hosts=()

  printf 'Lancement sur %d machine(s)\n' "$total"
  printf 'Chemin distant   : %s\n' "$REMOTE_PATH"
  printf 'Rapports locaux  : %s\n' "$REMOTE_REPORT_DIR"
  printf 'Timeout SSH      : %ss\n\n' "$REMOTE_TIMEOUT"

  # ── Lancer tous les jobs en parallèle ──────────────────────────────────
  local host i=0
  for host in "${REMOTE_HOSTS[@]}"; do
    remote_validate_host "$host"

    local safe_host out_file err_file status_file
    safe_host="${host//[:@\/]/_}"
    out_file=$(mktemp "${TMPDIR:-/tmp}/remote_out_${safe_host}.XXXXXX") \
      || die "mktemp échoué pour out_file"
    err_file=$(mktemp "${TMPDIR:-/tmp}/remote_err_${safe_host}.XXXXXX") \
      || die "mktemp échoué pour err_file"
    status_file=$(mktemp "${TMPDIR:-/tmp}/remote_st_${safe_host}.XXXXXX") \
      || die "mktemp échoué pour status_file"
    printf '255' > "$status_file"   # valeur sentinelle = erreur par défaut

    remote_run_host "$host" "$out_file" "$err_file" "$status_file" &
    pids+=($!)
    out_files+=("$out_file")
    err_files+=("$err_file")
    status_files+=("$status_file")
    ordered_hosts+=("$host")

    printf '  → %-40s  [PID %d]\n' "$host" "${pids[$i]}"
    (( i++ )) || true
  done

  printf '\nAttente de la fin des %d job(s)...\n\n' "$total"

  local pid
  for pid in "${pids[@]}"; do
    wait "$pid" 2>/dev/null || true
  done

  # ── Collecter les résultats et générer les rapports ────────────────────
  local ok_count=0 fail_count=0
  local -a summary_lines=()
  local sep sep2
  sep='========================================================================'
  sep2='------------------------------------------------------------------------'

  for (( i=0; i<total; i++ )); do
    host="${ordered_hosts[$i]}"

    local rc_val
    rc_val=$(cat "${status_files[$i]}" 2>/dev/null) || rc_val=255
    rc_val="${rc_val//[^0-9]/}"
    [[ -z "$rc_val" ]] && rc_val=255

    local safe_host report_file status_label
    safe_host="${host//[:@\/]/_}"

    if (( rc_val == 0 || rc_val == 2 )); then
      report_file=$(remote_publish_report "Report" "$safe_host" "$timestamp" "${out_files[$i]}")
      if (( rc_val == 2 )); then
        status_label="OK (partiel)"
      else
        status_label="OK"
      fi
      (( ok_count++ )) || true
    else
      # Conserver le stderr dans un fichier Error_ pour faciliter le débogage
      report_file=$(remote_publish_report "Error" "$safe_host" "$timestamp" "${err_files[$i]}" "$host" "$rc_val")
      status_label="ÉCHEC (rc=${rc_val})"
      (( fail_count++ )) || true
    fi

    summary_lines+=("$(printf '  %-42s  %-16s  %s' "$host" "$status_label" "$report_file")")

    rm -f -- "${out_files[$i]}" "${err_files[$i]}" "${status_files[$i]}"
  done

  # ── Tableau récapitulatif ──────────────────────────────────────────────
  echo "$sep"
  echo "  RÉCAPITULATIF"
  echo "$sep"
  printf '  %-42s  %-16s  %s\n' "HÔTE" "STATUT" "RAPPORT LOCAL"
  echo "$sep2"
  local line
  for line in "${summary_lines[@]}"; do
    echo "$line"
  done
  echo "$sep2"
  printf '  Succès : %d / %d   Échecs : %d / %d\n' \
    "$ok_count" "$total" "$fail_count" "$total"
  echo "$sep"

  (( fail_count == 0 ))
}
