#!/usr/bin/env bash
# Compare TheevuZip -1 to -4 with zstd, 7-Zip (or xz) and brotli on your own folders, from folder to archive and
# back. Linux, GNU time.
#
#   cargo build --release
#   tools/figures.sh OUT_DIR FOLDER...
#
# Every run is one line of OUT_DIR/results.tsv: packed size, packing and unpacking time, peak memory of the largest
# process, whether the unpacked files equal the originals, and how many cores other programs kept busy. Lines already
# there are not measured again, so a stopped run carries on. Give only OUT_DIR to print the tables again.
# Tools take turns, round after round, in reverse order every other round; the tables show median wall-clock times.
# A time measured while other programs ran is marked with * and the tables are then called unofficial.
# zstd, xz and brotli pack a tar of the folder (their times include tar); TheevuZip and 7-Zip read the folder itself.
#
# TVZ        the program (default: target/release/theevuzip)
# THREADSETS thread counts to measure, the one with the repeats first (default: all, then 1)
# ROUNDS     rounds with the first thread count for TheevuZip -1 to -3 and zstd -3, -9 (default 5; TheevuZip -4 at
#            most 3). Everything else runs once; the slow rivals (zstd -19 and -22, 7-Zip) only with the first count.
# EVERYTHING 1: also the slow rivals with the other thread counts, and brotli -q 11 once (hours on large folders)
# LOAD_MOST  busy cores above which a time counts as disturbed (default 0.5). Under WSL, Windows programs are unseen.
# RUN        a command put in front of each measurement, such as a lock that keeps the machine to one user
set -euo pipefail
export LC_ALL=C
[ $# -ge 1 ] || { sed -n '2,23p' "$0"; exit 2; }
here=$(cd "$(dirname "$0")/.." && pwd)
TVZ=${TVZ:-$here/target/release/theevuzip}
cores=$(nproc)
THREADSETS=${THREADSETS:-$cores 1}
ROUNDS=${ROUNDS:-5}
EVERYTHING=${EVERYTHING:-0}
LOAD_MOST=${LOAD_MOST:-0.5}
RUN=${RUN:-}
out=$1
shift
mkdir -p "$out"
out=$(cd "$out" && pwd)
results=$out/results.tsv
work=$out/work

table() {
    [ -s "$results" ] || return 0
    awk -F'\t' -v most="$LOAD_MOST" '
    function median(list,    n, a, i, j, t) {
        n = split(list, a, " ")
        for (i = 2; i <= n; i++) for (j = i; j > 1 && a[j] + 0 < a[j - 1] + 0; j--) { t = a[j]; a[j] = a[j - 1]; a[j - 1] = t }
        return n % 2 ? a[(n + 1) / 2] : (a[n / 2] + a[n / 2 + 1]) / 2
    }
    function row(k, b, p, u, mp, mu, r, c, star) { printf "| %s | %.2f | %.2f%s | %.2f%s | %d | %d | %d | %s |\n", k, b / 1e6, p, star, u, star, mp, mu, r, c }
    function head(t) { printf "\n%s\n\n| tool, threads | MB | pack s | unpack s | pack peak MB | unpack peak MB | runs | check |\n|---|---|---|---|---|---|---|---|\n", t }
    NR == 1 { next }
    {
        f = $1; k = $4 " " $5 ", " $6
        if (!(f in size)) { folders[++nf] = f; size[f] = $2; files[f] = $3 }
        if (!(k in seen)) { keys[++nk] = k; seen[k] = 1 }
        if (!((f, k) in packed)) packed[f, k] = $8
        ps[f, k] = ps[f, k] " " $9; us[f, k] = us[f, k] " " $10
        if ($11 + 0 > pm[f, k]) pm[f, k] = $11
        if ($12 + 0 > um[f, k]) um[f, k] = $12
        if ($13 != "same") bad[f, k] = $13
        if ($14 + 0 > most) { loaded[f, k] = 1; disturbed++ }
        runs[f, k]++
    }
    END {
        if (disturbed) printf "\nUNOFFICIAL: %d of %d runs were measured while other programs used the machine (times marked *).\n", disturbed, NR - 1
        total = 0
        for (i = 1; i <= nf; i++) {
            f = folders[i]; total += size[f]
            head(sprintf("%s: %d files, %.2f MB", f, files[f], size[f] / 1e6))
            for (j = 1; j <= nk; j++) if ((f, k = keys[j]) in packed)
                row(k, packed[f, k], median(ps[f, k]), median(us[f, k]), pm[f, k], um[f, k], runs[f, k], (f, k) in bad ? bad[f, k] : "same", (f, k) in loaded ? "*" : "")
        }
        head(sprintf("All %d folders, %.2f MB (sizes and median times added, the largest peak)", nf, total / 1e6))
        for (j = 1; j <= nk; j++) {
            k = keys[j]; b = p = u = mp = mu = n = r = 0; c = "same"; star = ""
            for (i = 1; i <= nf; i++) if (((f = folders[i]), k) in packed) {
                n++; b += packed[f, k]; p += median(ps[f, k]); u += median(us[f, k])
                if (pm[f, k] > mp) mp = pm[f, k]
                if (um[f, k] > mu) mu = um[f, k]
                if (!r || runs[f, k] < r) r = runs[f, k]
                if ((f, k) in bad) c = bad[f, k]
                if ((f, k) in loaded) star = "*"
            }
            if (n == nf) row(k, b, p, u, mp, mu, r, c, star); else printf "| %s | only %d of %d folders measured |||||||\n", k, n, nf
        }
    }' "$results"
}

if [ $# -eq 0 ]; then
    cat "$out/versions.txt"
    table
    exit 0
fi

[ -x "$TVZ" ] || { echo "no program at $TVZ: cargo build --release" >&2; exit 2; }
for tool in zstd tar /usr/bin/time; do
    command -v "$tool" > /dev/null || { echo "$tool is needed" >&2; exit 2; }
done
seven=
for s in 7zz 7z 7za ${SEVENZ:-}; do command -v "$s" > /dev/null && { seven=$s; break; }; done
[ -n "$seven" ] || command -v xz > /dev/null || { echo "7-Zip or xz is needed" >&2; exit 2; }
brotli=
if [ "$EVERYTHING" = 1 ] && command -v brotli > /dev/null; then brotli=brotli; fi

versions=$(
    echo "program: $(sha256sum "$TVZ" | cut -c1-16) (start of its SHA-256)"
    zstd -V | tr -d '*' | sed 's/^ */zstd: /'
    if [ -n "$seven" ]; then
        echo "7-Zip: $("$seven" i 2> /dev/null | grep -m1 '7-Zip')"
    else
        echo "xz: $(xz -V | head -1)"
    fi
    tar --version | head -1 | sed 's/^/tar: /'
    echo "processor: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //'), $cores threads seen"
    echo "system: $(uname -sr)"
)
if [ -f "$out/versions.txt" ] && [ "$(cat "$out/versions.txt")" != "$versions" ]; then
    echo "the tools or the machine differ from those in $out/versions.txt: use a new OUT_DIR" >&2
    exit 2
fi
printf '%s\n' "$versions" | tee "$out/versions.txt"
[ -z "$brotli" ] || brotli --version
[ -s "$results" ] || printf 'folder\tbytes\tfiles\ttool\tsetting\tthreads\tround\tpacked\tpack_s\tunpack_s\tpack_MB\tunpack_MB\tcheck\tbusy\n' > "$results"

# cores kept busy by whatever runs now, over a quarter of a second (this script is asleep meanwhile)
busy() {
    local a b
    a=$(head -1 /proc/stat)
    sleep 0.25
    b=$(head -1 /proc/stat)
    awk -v a="$a" -v b="$b" -v n="$cores" 'BEGIN {
        split(a, x); split(b, y)
        for (i = 2; i <= 9; i++) all += y[i] - x[i]
        idle = y[5] + y[6] - x[5] - x[6]
        printf "%.1f", (all > 0 ? n * (all - idle) / all : 0) }'
}

# seconds and peak memory (MB, the largest process) of one command
measure() {
    # shellcheck disable=SC2086
    $RUN /usr/bin/time -o "$work/time" -f '%e %M' "$@" > "$work/log" 2>&1 || return 1
    awk 'END { printf "%s %d", $1, $2 / 1024 }' "$work/time"
}

one() { # tool setting threads round
    local key packed p u check=same load after args
    key=$(printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t' "$name" "$bytes" "$files" "$1" "$2" "$3" "$4")
    grep -qF -- "$key" "$results" && return 0
    rm -rf "${work:?}"
    mkdir -p "$work/out"
    find "$folder" -type f -exec cat {} + > /dev/null # everything starts from the file cache
    load=$(busy)
    case $1 in
        theevuzip)
            p=$(measure "$TVZ" pack "$folder" "$work/a" "$2" --threads "$3") || check=pack-failed
            [ $check != same ] || u=$(measure "$TVZ" unpack "$work/a" "$work/out" --threads "$3") || check=unpack-failed
            ;;
        zstd)
            args="-T$3"
            [ "$3" != 1 ] || args=--single-thread
            [ "$2" != -22 ] || args="$args --ultra"
            args="$args $2"
            p=$(measure bash -o pipefail -c 'tar -C "$1" -cf - . | zstd -q --long=27 $2 -o "$3"' _ "$folder" "$args" "$work/a") || check=pack-failed
            [ $check != same ] || u=$(measure bash -o pipefail -c 'zstd -q -d --long=27 -c "$1" | tar -C "$2" -xf -' _ "$work/a" "$work/out") || check=unpack-failed
            ;;
        7-Zip)
            p=$(measure bash -c 'cd "$1" && "$2" a -t7z -bd "$3" -mmt="$4" "$5" .' _ "$folder" "$seven" "$2" "$3" "$work/a.7z") || check=pack-failed
            [ $check != same ] || { u=$(measure "$seven" x -bd -mmt="$3" "-o$work/out" "$work/a.7z") || check=unpack-failed; mv "$work/a.7z" "$work/a"; }
            ;;
        xz)
            p=$(measure bash -o pipefail -c 'tar -C "$1" -cf - . | xz -T"$2" "$3" > "$4"' _ "$folder" "$3" "$2" "$work/a") || check=pack-failed
            [ $check != same ] || u=$(measure bash -o pipefail -c 'xz -d -T"$1" -c "$2" | tar -C "$3" -xf -' _ "$3" "$work/a" "$work/out") || check=unpack-failed
            ;;
        brotli)
            p=$(measure bash -o pipefail -c 'tar -C "$1" -cf - . | brotli -q 11 --large_window=27 -c > "$2"' _ "$folder" "$work/a") || check=pack-failed
            [ $check != same ] || u=$(measure bash -o pipefail -c 'brotli -d --large_window=27 -c "$1" | tar -C "$2" -xf -' _ "$work/a" "$work/out") || check=unpack-failed
            ;;
    esac
    after=$(busy)
    load=$(awk -v a="$load" -v b="$after" 'BEGIN { print (a + 0 > b + 0 ? a : b) }')
    if [ $check = same ]; then
        diff -r --no-dereference "$folder" "$work/out" > /dev/null || check=DIFFERS
        packed=$(stat -c %s "$work/a")
        printf '%s%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$key" "$packed" "${p% *}" "${u% *}" "${p#* }" "${u#* }" "$check" "$load" >> "$results"
        echo "$name $1 $2, $3 threads, round $4: $packed bytes, pack ${p% *} s, unpack ${u% *} s, $check, busy $load"
    else
        echo "$name $1 $2, $3 threads: $check (not recorded)" >&2
        cat "$work/log" >&2
        failed=1
    fi
    rm -rf "${work:?}"
}

# the runs of round $1 with $2 threads, one "tool setting" per line
turns() {
    local round=$1 threads=$2 level main=0
    [ "$threads" != "$first" ] || main=1
    [ "$main" = 1 ] || [ "$round" = 1 ] || return 0
    for level in -1 -2 -3 -4; do if [ $level != -4 ] || [ "$round" -le 3 ]; then echo "theevuzip $level"; fi; done
    for level in -3 -9; do echo "zstd $level"; done
    [ "$round" = 1 ] || return 0
    if [ "$main" = 1 ] || [ "$EVERYTHING" = 1 ]; then
        echo "zstd -19"
        echo "zstd -22"
        if [ -n "$seven" ]; then echo "7-Zip -mx=9"; else echo "xz -9"; fi
    fi
    if [ -n "$brotli" ] && [ "$threads" = 1 ]; then echo "brotli -11"; fi
}

failed=0
first=${THREADSETS%% *}
for folder in "$@"; do
    folder=$(cd "$folder" && pwd)
    name=$(basename "$folder")
    bytes=$(find "$folder" -type f -printf '%s\n' | awk '{ s += $1 } END { printf "%.0f", s }')
    files=$(find "$folder" -type f | wc -l)
    for ((round = 1; round <= ROUNDS; round++)); do
        for threads in $THREADSETS; do
            list=$(turns "$round" "$threads")
            ((round % 2)) || list=$(printf '%s\n' "$list" | tac)
            while read -r tool setting; do
                [ -z "$tool" ] || one "$tool" "$setting" "$threads" "$round" < /dev/null
            done <<< "$list"
        done
    done
done
table
exit $failed
