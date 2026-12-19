#!/usr/bin/env bash
# Reproducible comparative benchmark: Morpheus vs installed AI coding CLIs.
#
# Measures cold-start `--version` median latency, peak RSS, and install
# footprint using `hyperfine` + GNU/BSD `time` when available, with a graceful
# pure-shell fallback. Missing external CLIs are skipped cleanly, and every
# probe is bounded by a 3-second timeout so a hung CLI never stalls the run.

set -euo pipefail

RUNS=5
TIMEOUT_SECS=3
MARKDOWN=0
MORPHEUS_BIN=""
EXTERNAL_CLIS=(claude codex opencode agy pi)

usage() {
    cat <<'EOF'
Usage: scripts/bench-compare.sh [OPTIONS]

Compare Morpheus against installed AI coding agent CLIs (claude, codex,
opencode, agy, pi) on cold-start latency, peak RSS, and install footprint.

Options:
  --runs N           Number of timed `--version` runs per CLI (default: 5)
  --morpheus PATH    Explicit path to the morpheus binary
  --markdown         Emit a copy-pasteable GitHub/HN Markdown table
  -h, --help         Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --runs)
            if [ "$#" -lt 2 ]; then
                echo "error: --runs requires a positive integer" >&2
                exit 2
            fi
            RUNS="$2"
            shift 2
            ;;
        --morpheus)
            if [ "$#" -lt 2 ]; then
                echo "error: --morpheus requires a path" >&2
                exit 2
            fi
            MORPHEUS_BIN="$2"
            shift 2
            ;;
        --markdown)
            MARKDOWN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$RUNS" in
    ''|*[!0-9]*)
        echo "error: --runs must be a positive integer (got: $RUNS)" >&2
        exit 2
        ;;
esac
if [ "$RUNS" -lt 1 ]; then
    echo "error: --runs must be >= 1" >&2
    exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

if [ -z "$MORPHEUS_BIN" ]; then
    if [ -x "$REPO_ROOT/target/release/morpheus" ]; then
        MORPHEUS_BIN="$REPO_ROOT/target/release/morpheus"
    elif [ -x "$REPO_ROOT/target/debug/morpheus" ]; then
        MORPHEUS_BIN="$REPO_ROOT/target/debug/morpheus"
    elif command -v morpheus >/dev/null 2>&1; then
        MORPHEUS_BIN="$(command -v morpheus)"
    else
        echo "error: morpheus binary not found (build with \`cargo build --release\` or pass --morpheus PATH)" >&2
        exit 1
    fi
fi

if [ ! -x "$MORPHEUS_BIN" ]; then
    echo "error: morpheus binary is not executable: $MORPHEUS_BIN" >&2
    exit 1
fi

HAS_HYPERFINE=0
if command -v hyperfine >/dev/null 2>&1; then
    HAS_HYPERFINE=1
fi

HAS_TIMEOUT=0
if command -v timeout >/dev/null 2>&1; then
    HAS_TIMEOUT=1
fi

TIME_BIN=""
TIME_MODE="none"
if [ -x /usr/bin/time ]; then
    TIME_BIN="/usr/bin/time"
elif TIME_CANDIDATE="$(type -P time 2>/dev/null || true)" && [ -n "$TIME_CANDIDATE" ] && [ -x "$TIME_CANDIDATE" ]; then
    TIME_BIN="$TIME_CANDIDATE"
fi

if [ -n "$TIME_BIN" ]; then
    if "$TIME_BIN" -v true 2>&1 | grep -qi "maximum resident set size"; then
        TIME_MODE="gnu"
    elif "$TIME_BIN" -l true 2>&1 | grep -qi "maximum resident set size"; then
        TIME_MODE="bsd"
    fi
fi

# Detect best monotonic/epoch millisecond clock for the pure-shell fallback.
CLOCK_MODE="sec"
if date +%s%3N 2>/dev/null | grep -Eq '^[0-9]{13,}$'; then
    CLOCK_MODE="gnu_date"
elif command -v python3 >/dev/null 2>&1; then
    CLOCK_MODE="python3"
elif command -v perl >/dev/null 2>&1; then
    CLOCK_MODE="perl"
fi

now_ms() {
    case "$CLOCK_MODE" in
        gnu_date) date +%s%3N ;;
        python3)  python3 -c 'import time; print(int(time.monotonic() * 1000))' ;;
        perl)     perl -MTime::HiRes=time -e 'printf "%d\n", time() * 1000' ;;
        *)        printf '%s000\n' "$(date +%s)" ;;
    esac
}

resolve_path() {
    local target="$1"
    if command -v readlink >/dev/null 2>&1 && readlink -f "$target" >/dev/null 2>&1; then
        readlink -f "$target"
    elif command -v realpath >/dev/null 2>&1; then
        realpath "$target"
    else
        printf '%s\n' "$target"
    fi
}

file_size_bytes() {
    local path="$1"
    if stat -c%s "$path" >/dev/null 2>&1; then
        stat -c%s "$path"
    elif stat -f%z "$path" >/dev/null 2>&1; then
        stat -f%z "$path"
    else
        wc -c < "$path" | tr -d ' '
    fi
}

bytes_to_mib() {
    awk -v b="$1" 'BEGIN { printf "%.1f MiB", b / 1048576.0 }'
}

# Report exact binary size for native executables, or package directory size
# for shell/JS wrapper entrypoints (e.g., npm/nix wrapped Node CLIs).
measure_footprint() {
    local bin_path="$1"
    local resolved
    resolved="$(resolve_path "$bin_path")"

    local first_two=""
    first_two="$(LC_ALL=C head -c 2 "$resolved" 2>/dev/null || true)"
    if [ "$first_two" = "#!" ]; then
        local pkg_dir=""
        case "$resolved" in
            /nix/store/*/*)
                pkg_dir="$(printf '%s\n' "$resolved" | awk -F/ '{print "/"$2"/"$3"/"$4}')"
                ;;
            */node_modules/@*/*/*)
                pkg_dir="$(printf '%s\n' "$resolved" | sed -E 's#(.*/node_modules/@[^/]+/[^/]+)/.*#\1#')"
                ;;
            */node_modules/*/*)
                pkg_dir="$(printf '%s\n' "$resolved" | sed -E 's#(.*/node_modules/[^/]+)/.*#\1#')"
                ;;
        esac
        if [ -n "$pkg_dir" ] && [ -d "$pkg_dir" ]; then
            local kb
            kb="$(du -sk "$pkg_dir" 2>/dev/null | awk '{print $1}')"
            if [ -n "$kb" ]; then
                awk -v k="$kb" 'BEGIN { printf "%.1f MiB (pkg)", k / 1024.0 }'
                return
            fi
        fi
        local sz
        sz="$(file_size_bytes "$resolved")"
        printf '%s (wrapper)\n' "$(bytes_to_mib "$sz")"
    else
        local sz
        sz="$(file_size_bytes "$resolved")"
        printf '%s (binary)\n' "$(bytes_to_mib "$sz")"
    fi
}

run_with_timeout() {
    if [ "$HAS_TIMEOUT" -eq 1 ]; then
        timeout "${TIMEOUT_SECS}s" "$@"
    else
        "$@"
    fi
}

measure_peak_rss_mib() {
    local bin_path="$1"
    local raw=""
    case "$TIME_MODE" in
        gnu)
            raw="$(run_with_timeout "$TIME_BIN" -v "$bin_path" --version 2>&1 >/dev/null || true)"
            local kb
            kb="$(printf '%s\n' "$raw" | awk -F: '/Maximum resident set size/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
            if [ -n "$kb" ] && [ "$kb" -gt 0 ]; then
                awk -v k="$kb" 'BEGIN { printf "%.1f", k / 1024.0 }'
                return
            fi
            ;;
        bsd)
            raw="$(run_with_timeout "$TIME_BIN" -l "$bin_path" --version 2>&1 >/dev/null || true)"
            local bytes
            bytes="$(printf '%s\n' "$raw" | awk '/maximum resident set size/ {print $1; exit}')"
            if [ -n "$bytes" ] && [ "$bytes" -gt 0 ]; then
                awk -v b="$bytes" 'BEGIN { printf "%.1f", b / 1048576.0 }'
                return
            fi
            ;;
    esac
    printf 'n/a\n'
}

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/morpheus-bench-compare.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

# Check that `<bin> --version` completes within TIMEOUT_SECS before timing.
probe_ok() {
    local bin_path="$1"
    if run_with_timeout "$bin_path" --version >/dev/null 2>&1; then
        return 0
    fi
    local rc=$?
    # Exit code 124 from GNU `timeout` means the command hung.
    if [ "$rc" -eq 124 ]; then
        return 124
    fi
    return 0
}

measure_cold_start_ms() {
    local bin_path="$1"
    local csv_file="$TMP_DIR/hf.csv"

    local probe_rc=0
    probe_ok "$bin_path" || probe_rc=$?
    if [ "$probe_rc" -eq 124 ]; then
        printf 'timeout\n'
        return
    fi

    if [ "$HAS_HYPERFINE" -eq 1 ]; then
        local cmd_str
        if [ "$HAS_TIMEOUT" -eq 1 ]; then
            cmd_str="timeout ${TIMEOUT_SECS}s $(printf '%q' "$bin_path") --version"
        else
            cmd_str="$(printf '%q' "$bin_path") --version"
        fi
        rm -f "$csv_file"
        if hyperfine --warmup 1 --runs "$RUNS" --ignore-failure --export-csv "$csv_file" "$cmd_str" >/dev/null 2>&1 && [ -s "$csv_file" ]; then
            local hf_ms
            hf_ms="$(awk -F, '
                NR == 1 {
                    for (i = 1; i <= NF; i++) {
                        if ($i == "median" || $i == "time_wall_clock_median") col = i
                        if ($i == "time_wall_clock_unit") ucol = i
                    }
                    next
                }
                NR == 2 && col > 0 {
                    val = $col + 0.0
                    unit = (ucol > 0) ? $ucol : "s"
                    if (unit == "ms") { printf "%.1f", val }
                    else if (unit == "us") { printf "%.1f", val / 1000.0 }
                    else { printf "%.1f", val * 1000.0 }
                }
            ' "$csv_file")"
            if [ -n "$hf_ms" ]; then
                printf '%s\n' "$hf_ms"
                return
            fi
        fi
    fi

    # Pure-shell fallback (no hyperfine required).
    local samples_file="$TMP_DIR/samples.txt"
    : > "$samples_file"
    local i=1
    while [ "$i" -le "$RUNS" ]; do
        local t0 t1 dt rc=0
        t0="$(now_ms)"
        run_with_timeout "$bin_path" --version >/dev/null 2>&1 || rc=$?
        t1="$(now_ms)"
        if [ "$rc" -eq 124 ]; then
            printf 'timeout\n'
            return
        fi
        dt=$((t1 - t0))
        if [ "$dt" -lt 0 ]; then
            dt=0
        fi
        printf '%s\n' "$dt" >> "$samples_file"
        i=$((i + 1))
    done

    sort -n "$samples_file" | awk '
        { a[NR] = $1 }
        END {
            if (NR == 0) { print "n/a"; exit }
            if (NR % 2 == 1) {
                printf "%.1f", a[(NR + 1) / 2]
            } else {
                printf "%.1f", (a[NR / 2] + a[NR / 2 + 1]) / 2.0
            }
        }
    '
}

relative_speed() {
    local base_ms="$1"
    local cur_ms="$2"
    local is_base="$3"
    if [ "$is_base" -eq 1 ]; then
        printf '1.0x\n'
        return
    fi
    if [ "$cur_ms" = "timeout" ] || [ "$cur_ms" = "n/a" ] || [ "$base_ms" = "timeout" ] || [ "$base_ms" = "n/a" ]; then
        printf 'n/a\n'
        return
    fi
    awk -v b="$base_ms" -v c="$cur_ms" 'BEGIN {
        if (b <= 0) { print "n/a" } else { printf "%.1fx", c / b }
    }'
}

NAMES=(morpheus)
PATHS=("$MORPHEUS_BIN")
SKIPPED=()

for cli in "${EXTERNAL_CLIS[@]}"; do
    if found="$(command -v "$cli" 2>/dev/null || true)" && [ -n "$found" ]; then
        NAMES+=("$cli")
        PATHS+=("$found")
    else
        SKIPPED+=("$cli")
    fi
done

MEDIANS=()
RSS_VALS=()
FOOTPRINTS=()

for idx in "${!NAMES[@]}"; do
    bin="${PATHS[$idx]}"
    MEDIANS+=("$(measure_cold_start_ms "$bin")")
    RSS_VALS+=("$(measure_peak_rss_mib "$bin")")
    FOOTPRINTS+=("$(measure_footprint "$bin")")
done

BASE_MS="${MEDIANS[0]}"
TIMING_TOOL="shell fallback ($CLOCK_MODE)"
if [ "$HAS_HYPERFINE" -eq 1 ]; then
    TIMING_TOOL="hyperfine"
fi
RSS_TOOL="unavailable"
if [ "$TIME_MODE" != "none" ]; then
    RSS_TOOL="$TIME_BIN ($TIME_MODE)"
fi

HOST_OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
HOST_ARCH="$(uname -m)"

if [ "$MARKDOWN" -eq 1 ]; then
    printf "### Comparative Harness Cold-Start & Footprint (\`%s/%s\`, %s runs)\n\n" "$HOST_OS" "$HOST_ARCH" "$RUNS"
    printf "| CLI | Cold Start (\`--version\` median) | Relative | Peak RSS (MiB) | Install Footprint |\n"
    printf '| --- | ---: | ---: | ---: | --- |\n'
    for idx in "${!NAMES[@]}"; do
        name="${NAMES[$idx]}"
        med="${MEDIANS[$idx]}"
        rss="${RSS_VALS[$idx]}"
        fp="${FOOTPRINTS[$idx]}"
        rel="$(relative_speed "$BASE_MS" "$med" "$([ "$idx" -eq 0 ] && echo 1 || echo 0)")"
        med_fmt="$med"
        if [ "$med" != "timeout" ] && [ "$med" != "n/a" ]; then
            med_fmt="${med} ms"
        fi
        if [ "$idx" -eq 0 ]; then
            printf "| **\`%s\`** | %s | %s | %s | %s |\n" "$name" "$med_fmt" "$rel" "$rss" "$fp"
        else
            printf "| \`%s\` | %s | %s | %s | %s |\n" "$name" "$med_fmt" "$rel" "$rss" "$fp"
        fi
    done
    if [ "${#SKIPPED[@]}" -gt 0 ]; then
        printf '\n*Skipped (not on PATH): %s*\n' "${SKIPPED[*]}"
    fi
    printf '\n*Timing: %s; Peak RSS: %s; Timeout: %ss per run.*\n' "$TIMING_TOOL" "$RSS_TOOL" "$TIMEOUT_SECS"
else
    printf 'Morpheus Comparative Benchmark (%s/%s, %s runs, %ss timeout)\n' "$HOST_OS" "$HOST_ARCH" "$RUNS" "$TIMEOUT_SECS"
    printf 'Timing: %s | Peak RSS: %s\n\n' "$TIMING_TOOL" "$RSS_TOOL"
    printf '%-12s %12s %10s %14s  %s\n' "CLI" "COLD START" "RELATIVE" "PEAK RSS" "FOOTPRINT"
    printf '%-12s %12s %10s %14s  %s\n' "------------" "------------" "----------" "--------------" "----------------------"
    for idx in "${!NAMES[@]}"; do
        name="${NAMES[$idx]}"
        med="${MEDIANS[$idx]}"
        rss="${RSS_VALS[$idx]}"
        fp="${FOOTPRINTS[$idx]}"
        rel="$(relative_speed "$BASE_MS" "$med" "$([ "$idx" -eq 0 ] && echo 1 || echo 0)")"
        med_fmt="$med"
        if [ "$med" != "timeout" ] && [ "$med" != "n/a" ]; then
            med_fmt="${med} ms"
        fi
        rss_fmt="$rss"
        if [ "$rss" != "n/a" ]; then
            rss_fmt="${rss} MiB"
        fi
        printf '%-12s %12s %10s %14s  %s\n' "$name" "$med_fmt" "$rel" "$rss_fmt" "$fp"
    done
    if [ "${#SKIPPED[@]}" -gt 0 ]; then
        printf '\nSkipped (not on PATH): %s\n' "${SKIPPED[*]}"
    fi
fi
