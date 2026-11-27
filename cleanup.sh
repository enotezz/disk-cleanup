#!/usr/bin/env bash
# macOS disk cleanup for a Kotlin/Android/iOS monorepo machine.
# Does NOT touch games (CrossOver/Steam), Photos, Documents, etc.
set -euo pipefail

SCRIPT_NAME="$(basename "$0")"
DRY_RUN=0
ASSUME_YES=0
QUIET=0

# Colors (disabled if not a TTY)
if [[ -t 1 ]]; then
  C_RESET=$'\033[0m'
  C_BOLD=$'\033[1m'
  C_DIM=$'\033[2m'
  C_GREEN=$'\033[32m'
  C_YELLOW=$'\033[33m'
  C_CYAN=$'\033[36m'
  C_RED=$'\033[31m'
else
  C_RESET= C_BOLD= C_DIM= C_GREEN= C_YELLOW= C_CYAN= C_RED=
fi

usage() {
  cat <<EOF
${C_BOLD}Usage:${C_RESET} $SCRIPT_NAME [options] [targets...]

${C_BOLD}Options:${C_RESET}
  -n, --dry-run     Show what would be deleted, change nothing
  -y, --yes         Do not ask for confirmation
  -q, --quiet       Less chatty (progress bar still shown)
  -h, --help        Show this help

${C_BOLD}Targets${C_RESET} (default: safe — caches only, no simulators/emulators):
  safe              gradle + android-studio + jetbrains + xcode-derived + brew + cocoapods
  gradle            ~/.gradle/caches
  android-studio    ~/Library/Caches/Google/AndroidStudio*
  jetbrains         ~/Library/Caches/JetBrains
  xcode-derived     ~/Library/Developer/Xcode/DerivedData
  xcode-archives    ~/Library/Developer/Xcode/Archives
  ios-sims          delete all iOS simulator devices + wipe device data
  ios-runtime       delete installed iOS simulator runtimes
  android-avd       ~/.android/avd
  android-images    \$ANDROID_HOME/system-images (or ~/Library/Android/sdk)
  android-models    ~/.android/models (Studio AI / Gemma)
  brew              Homebrew cache
  cocoapods         CocoaPods cache
  all               everything above

${C_BOLD}Examples:${C_RESET}
  $SCRIPT_NAME --dry-run
  $SCRIPT_NAME -y safe
  $SCRIPT_NAME -y android-avd android-images android-models ios-sims ios-runtime
EOF
}

log()  { [[ $QUIET -eq 1 ]] || printf '%s\n' "$*"; }
warn() { printf '%s%s%s\n' "$C_YELLOW" "$*" "$C_RESET" >&2; }
die()  { printf '%s%s%s\n' "$C_RED" "$*" "$C_RESET" >&2; exit 1; }

# Human-readable size of a path (0 if missing). Uses du -sk for speed.
path_bytes() {
  local path="$1"
  if [[ ! -e "$path" ]]; then
    echo 0
    return
  fi
  # -sk: kilobytes; multiply by 1024
  local kb
  kb="$(du -sk "$path" 2>/dev/null | awk '{print $1}')"
  echo $(( ${kb:-0} * 1024 ))
}

fmt_bytes() {
  local b=${1:-0}
  if command -v numfmt >/dev/null 2>&1; then
    numfmt --to=iec --suffix=B "$b" 2>/dev/null && return
  fi
  awk -v b="$b" 'BEGIN {
    split("B KB MB GB TB", u, " ")
    for (i = 1; b >= 1024 && i < 5; i++) b /= 1024
    printf (i==1 ? "%d%s" : "%.1f%s"), b, u[i]
  }'
}

# ── progress bar ─────────────────────────────────────────────────────────────
PROGRESS_TOTAL=0
PROGRESS_DONE=0
PROGRESS_LABEL=""
BAR_WIDTH=36

draw_progress() {
  local done=$1 total=$2 label=${3:-}
  local pct=0 filled empty bar i
  if (( total > 0 )); then
    pct=$(( done * 100 / total ))
  fi
  filled=$(( pct * BAR_WIDTH / 100 ))
  empty=$(( BAR_WIDTH - filled ))
  bar=""
  for (( i = 0; i < filled; i++ )); do bar+="█"; done
  for (( i = 0; i < empty; i++ )); do bar+="░"; done
  # carriage return — stay on one line
  printf '\r%s[%s]%s %3d%%  %s%s%s' \
    "$C_CYAN" "$bar" "$C_RESET" "$pct" "$C_DIM" "$label" "$C_RESET"
  if (( done >= total && total > 0 )); then
    printf '\n'
  fi
}

progress_begin() {
  PROGRESS_TOTAL=$1
  PROGRESS_DONE=0
  PROGRESS_LABEL=${2:-}
  draw_progress 0 "$PROGRESS_TOTAL" "$PROGRESS_LABEL"
}

progress_step() {
  PROGRESS_LABEL=${1:-$PROGRESS_LABEL}
  PROGRESS_DONE=$(( PROGRESS_DONE + 1 ))
  draw_progress "$PROGRESS_DONE" "$PROGRESS_TOTAL" "$PROGRESS_LABEL"
}

# ── cleanup primitives ───────────────────────────────────────────────────────
rm_path() {
  local path="$1"
  if [[ ! -e "$path" ]]; then
    return 0
  fi
  if [[ $DRY_RUN -eq 1 ]]; then
    log "  ${C_DIM}dry-run${C_RESET} rm -rf $path"
    return 0
  fi
  rm -rf "$path"
}

run_cmd() {
  if [[ $DRY_RUN -eq 1 ]]; then
    log "  ${C_DIM}dry-run${C_RESET} $*"
    return 0
  fi
  "$@" >/dev/null 2>&1 || true
}

android_sdk_root() {
  if [[ -n "${ANDROID_HOME:-}" && -d "$ANDROID_HOME" ]]; then
    echo "$ANDROID_HOME"
  elif [[ -n "${ANDROID_SDK_ROOT:-}" && -d "$ANDROID_SDK_ROOT" ]]; then
    echo "$ANDROID_SDK_ROOT"
  elif [[ -d "$HOME/Library/Android/sdk" ]]; then
    echo "$HOME/Library/Android/sdk"
  else
    echo ""
  fi
}

# Each target: name|description|estimate_fn|clean_fn
# Implemented as bash functions below.

estimate_gradle() {
  path_bytes "$HOME/.gradle/caches"
}
clean_gradle() {
  run_cmd "$HOME/dev/tc-mono/gradlew" --stop 2>/dev/null || true
  # Prefer stopping any gradle daemon gently
  if command -v pkill >/dev/null 2>&1; then
    run_cmd pkill -f 'GradleDaemon' || true
  fi
  rm_path "$HOME/.gradle/caches"
  mkdir -p "$HOME/.gradle/caches"
}

estimate_android_studio() {
  local total=0 p
  for p in "$HOME"/Library/Caches/Google/AndroidStudio*; do
    [[ -e "$p" ]] || continue
    total=$(( total + $(path_bytes "$p") ))
  done
  echo "$total"
}
clean_android_studio() {
  local p
  for p in "$HOME"/Library/Caches/Google/AndroidStudio*; do
    [[ -e "$p" ]] || continue
    rm_path "$p"
  done
}

estimate_jetbrains() {
  path_bytes "$HOME/Library/Caches/JetBrains"
}
clean_jetbrains() {
  rm_path "$HOME/Library/Caches/JetBrains"
}

estimate_xcode_derived() {
  path_bytes "$HOME/Library/Developer/Xcode/DerivedData"
}
clean_xcode_derived() {
  rm_path "$HOME/Library/Developer/Xcode/DerivedData"
  mkdir -p "$HOME/Library/Developer/Xcode/DerivedData"
}

estimate_xcode_archives() {
  path_bytes "$HOME/Library/Developer/Xcode/Archives"
}
clean_xcode_archives() {
  rm_path "$HOME/Library/Developer/Xcode/Archives"
  mkdir -p "$HOME/Library/Developer/Xcode/Archives"
}

estimate_ios_sims() {
  local a b
  a=$(path_bytes "$HOME/Library/Developer/CoreSimulator/Devices")
  b=$(path_bytes "$HOME/Library/Developer/CoreSimulator/Caches")
  echo $(( a + b ))
}
clean_ios_sims() {
  if command -v xcrun >/dev/null 2>&1; then
    run_cmd xcrun simctl shutdown all
    run_cmd xcrun simctl delete all
    run_cmd xcrun simctl delete unavailable
  fi
  rm_path "$HOME/Library/Developer/CoreSimulator/Devices"
  rm_path "$HOME/Library/Developer/CoreSimulator/Caches"
  rm_path "$HOME/Library/Developer/CoreSimulator/Temp"
  mkdir -p "$HOME/Library/Developer/CoreSimulator/Devices"
}

estimate_ios_runtime() {
  # Prefer /Library volume size; fallback to AssetsV2 if present
  local a
  a=$(path_bytes "/Library/Developer/CoreSimulator/Volumes")
  if (( a == 0 )); then
    a=$(path_bytes "/Library/Developer/CoreSimulator")
  fi
  echo "$a"
}
clean_ios_runtime() {
  if ! command -v xcrun >/dev/null 2>&1; then
    warn "xcrun not found — skip ios-runtime"
    return 0
  fi
  # Delete every listed disk image by UUID / name
  local line id
  while IFS= read -r line; do
    # lines like: iOS 26.5 (23F77) - C793C47F-...
    id="$(echo "$line" | grep -Eo '[0-9A-F]{8}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{12}' | head -1 || true)"
    if [[ -n "$id" ]]; then
      run_cmd xcrun simctl runtime delete "$id"
    fi
  done < <(xcrun simctl runtime list 2>/dev/null || true)

  # Wait a bit for async delete
  local i
  for (( i = 0; i < 20; i++ )); do
    if ! xcrun simctl runtime list 2>/dev/null | grep -q 'iOS\|Deleting'; then
      break
    fi
    sleep 1
  done
}

estimate_android_avd() {
  path_bytes "$HOME/.android/avd"
}
clean_android_avd() {
  run_cmd pkill -f qemu-system || true
  rm_path "$HOME/.android/avd"
  mkdir -p "$HOME/.android/avd"
}

estimate_android_images() {
  local sdk
  sdk="$(android_sdk_root)"
  [[ -n "$sdk" ]] || { echo 0; return; }
  path_bytes "$sdk/system-images"
}
clean_android_images() {
  local sdk
  sdk="$(android_sdk_root)"
  [[ -n "$sdk" ]] || return 0
  rm_path "$sdk/system-images"
  mkdir -p "$sdk/system-images"
}

estimate_android_models() {
  path_bytes "$HOME/.android/models"
}
clean_android_models() {
  rm_path "$HOME/.android/models"
  mkdir -p "$HOME/.android/models"
}

estimate_brew() {
  if command -v brew >/dev/null 2>&1; then
    # brew --cache dir
    local c
    c="$(brew --cache 2>/dev/null || true)"
    path_bytes "${c:-/dev/null}"
  else
    path_bytes "$HOME/Library/Caches/Homebrew"
  fi
}
clean_brew() {
  if command -v brew >/dev/null 2>&1; then
    if [[ $DRY_RUN -eq 1 ]]; then
      log "  ${C_DIM}dry-run${C_RESET} brew cleanup -s --prune=all"
    else
      brew cleanup -s --prune=all >/dev/null 2>&1 || true
    fi
  fi
  rm_path "$HOME/Library/Caches/Homebrew"
}

estimate_cocoapods() {
  path_bytes "$HOME/Library/Caches/CocoaPods"
}
clean_cocoapods() {
  rm_path "$HOME/Library/Caches/CocoaPods"
}

# Target registry
declare -a TARGET_ORDER=()
declare -A TARGET_DESC=()

register_target() {
  local name=$1 desc=$2
  TARGET_ORDER+=("$name")
  TARGET_DESC["$name"]="$desc"
}

register_target gradle          "Gradle caches (~/.gradle/caches)"
register_target android-studio  "Android Studio IDE caches"
register_target jetbrains       "JetBrains IDE caches"
register_target xcode-derived   "Xcode DerivedData"
register_target xcode-archives  "Xcode Archives"
register_target ios-sims        "iOS simulator devices"
register_target ios-runtime     "iOS simulator runtimes"
register_target android-avd     "Android Virtual Devices"
register_target android-images  "Android SDK system-images"
register_target android-models  "Android Studio AI models (~/.android/models)"
register_target brew            "Homebrew cache"
register_target cocoapods       "CocoaPods cache"

SAFE_TARGETS=(gradle android-studio jetbrains xcode-derived brew cocoapods)
ALL_TARGETS=("${TARGET_ORDER[@]}")

estimate_of() {
  "estimate_${1//-/_}"
}
clean_of() {
  "clean_${1//-/_}"
}

expand_selection() {
  local -a raw=("$@") out=() t
  if (( ${#raw[@]} == 0 )); then
    raw=(safe)
  fi
  for t in "${raw[@]}"; do
    case "$t" in
      safe) out+=("${SAFE_TARGETS[@]}") ;;
      all)  out+=("${ALL_TARGETS[@]}") ;;
      *)
        if [[ -z "${TARGET_DESC[$t]+x}" ]]; then
          die "Unknown target: $t (see --help)"
        fi
        out+=("$t")
        ;;
    esac
  done
  # unique preserve order
  local -A seen=()
  local -a uniq=()
  for t in "${out[@]}"; do
    [[ -n "${seen[$t]:-}" ]] && continue
    seen["$t"]=1
    uniq+=("$t")
  done
  printf '%s\n' "${uniq[@]}"
}

free_bytes() {
  # Available on Data volume
  df -k /System/Volumes/Data 2>/dev/null | awk 'NR==2 {print $4 * 1024}'
}

# ── args ─────────────────────────────────────────────────────────────────────
ARGS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    -n|--dry-run) DRY_RUN=1; shift ;;
    -y|--yes)     ASSUME_YES=1; shift ;;
    -q|--quiet)   QUIET=1; shift ;;
    -h|--help)    usage; exit 0 ;;
    --)           shift; ARGS+=("$@"); break ;;
    -*)           die "Unknown option: $1" ;;
    *)            ARGS+=("$1"); shift ;;
  esac
done

mapfile -t SELECTED < <(expand_selection "${ARGS[@]+"${ARGS[@]}"}")

# ── plan ─────────────────────────────────────────────────────────────────────
FREE_BEFORE=$(free_bytes)
log ""
log "${C_BOLD}Disk cleanup plan${C_RESET}"
if [[ $DRY_RUN -eq 1 ]]; then
  log "${C_YELLOW}DRY-RUN — nothing will be deleted${C_RESET}"
fi
log "${C_DIM}Free before: $(fmt_bytes "$FREE_BEFORE")${C_RESET}"
log ""

declare -a PLAN_TARGETS=()
declare -a PLAN_SIZES=()
TOTAL_ESTIMATE=0

log "Scanning…"
progress_begin "${#SELECTED[@]}" "estimating"
for t in "${SELECTED[@]}"; do
  size=$(estimate_of "$t")
  progress_step "$t"
  PLAN_TARGETS+=("$t")
  PLAN_SIZES+=("$size")
  TOTAL_ESTIMATE=$(( TOTAL_ESTIMATE + size ))
done

log ""
printf '%s\n' "──────────────────────────────────────────────────"
idx=0
for t in "${PLAN_TARGETS[@]}"; do
  size=${PLAN_SIZES[$idx]}
  printf '  %-18s %10s   %s\n' "$t" "$(fmt_bytes "$size")" "${TARGET_DESC[$t]}"
  idx=$((idx + 1))
done
printf '%s\n' "──────────────────────────────────────────────────"
printf '  %-18s %10s\n' "TOTAL" "$(fmt_bytes "$TOTAL_ESTIMATE")"
log ""

if (( TOTAL_ESTIMATE == 0 )); then
  log "${C_GREEN}Nothing to clean — already lean.${C_RESET}"
  exit 0
fi

if [[ $ASSUME_YES -eq 0 && $DRY_RUN -eq 0 ]]; then
  printf '%sProceed? [y/N] %s' "$C_BOLD" "$C_RESET"
  read -r answer
  case "$answer" in
    y|Y|yes|YES) ;;
    *) log "Aborted."; exit 1 ;;
  esac
fi

# ── execute ──────────────────────────────────────────────────────────────────
log ""
log "${C_BOLD}Cleaning…${C_RESET}"
progress_begin "${#PLAN_TARGETS[@]}" "starting"
idx=0
for t in "${PLAN_TARGETS[@]}"; do
  progress_step "$t"
  clean_of "$t"
  idx=$((idx + 1))
done

FREE_AFTER=$(free_bytes)
FREED=$(( FREE_AFTER - FREE_BEFORE ))
if (( FREED < 0 )); then FREED=0; fi

log ""
log "${C_GREEN}${C_BOLD}Done.${C_RESET}"
log "  Free before: $(fmt_bytes "$FREE_BEFORE")"
log "  Free after:  $(fmt_bytes "$FREE_AFTER")"
log "  Reclaimed:   ${C_GREEN}$(fmt_bytes "$FREED")${C_RESET}  ${C_DIM}(estimate was $(fmt_bytes "$TOTAL_ESTIMATE"))${C_RESET}"
if [[ $DRY_RUN -eq 1 ]]; then
  log "  ${C_YELLOW}(dry-run — disk unchanged)${C_RESET}"
fi
log ""
