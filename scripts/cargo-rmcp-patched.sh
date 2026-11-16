#!/usr/bin/env bash
# Run Cargo against the pinned crates.io releases plus the repository's patches.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ $# -eq 0 ]]; then
    echo "usage: $0 <cargo subcommand> [arguments...]" >&2
    exit 2
fi

sha256_file() {
    if command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        sha256sum "$1" | awk '{print $1}'
    fi
}

# fetch_patched_crate <crate> <version> <archive-sha256> <patch-file> <cache-name>
#
# Downloads the pinned crates.io release, verifies its SHA-256, applies the
# patch and caches the result under target/<cache-name>/<patch-sha256>/.
# Sets `patched_crate_dir` and `patched_cache_dir` for the caller.
fetch_patched_crate() {
    local name="$1" version="$2" archive_sha256="$3" patch="$4" cache_name="$5"
    local patch_sha256 cache_dir crate_dir actual_sha256 patch_present
    patch_sha256="$(sha256_file "$patch")"
    cache_dir="$repo_root/target/$cache_name/$patch_sha256"
    crate_dir="$cache_dir/$name-$version"
    if [[ ! -f "$crate_dir/.peri-patch-sha256" ]]; then
        mkdir -p "$cache_dir"
        staging_dir="$(mktemp -d "$cache_dir/staging.XXXXXXXX")"
        trap 'rm -rf "$staging_dir"' EXIT
        curl --fail --location --silent --show-error \
            "https://static.crates.io/crates/$name/$name-$version.crate" \
            -o "$staging_dir/$name.crate"
        actual_sha256="$(sha256_file "$staging_dir/$name.crate")"
        if [[ "$actual_sha256" != "$archive_sha256" ]]; then
            echo "$name $version archive checksum mismatch" >&2
            exit 1
        fi
        tar -xzf "$staging_dir/$name.crate" -C "$staging_dir"
        if command -v patch >/dev/null 2>&1; then
            patch --dry-run --batch -p1 -d "$staging_dir/$name-$version" < "$patch" >/dev/null
            patch --batch -p1 -d "$staging_dir/$name-$version" < "$patch"
        else
            # Git Bash may not ship `patch`. A nested temporary repository makes
            # git apply target the extracted crate instead of the Peri repository.
            git init -q "$staging_dir/$name-$version"
            git -C "$staging_dir/$name-$version" apply --check "$patch"
            git -C "$staging_dir/$name-$version" apply "$patch"
        fi
        printf '%s\n' "$patch_sha256" > "$staging_dir/$name-$version/.peri-patch-sha256"
        if [[ -f "$crate_dir/.peri-patch-sha256" ]]; then
            : # Another invocation finished first; reuse its cache.
        else
            # Replace interrupted or partial caches instead of leaving them in place.
            rm -rf "$crate_dir"
            mv "$staging_dir/$name-$version" "$crate_dir"
        fi
        rm -rf "$staging_dir"
        trap - EXIT
    fi

    if [[ "$(cat "$crate_dir/.peri-patch-sha256")" != "$patch_sha256" ]]; then
        echo "patched $name cache is incomplete; move $cache_dir aside and retry" >&2
        exit 1
    fi
    if command -v patch >/dev/null 2>&1; then
        patch_present=$(patch --dry-run --batch -R -p1 -d "$crate_dir" < "$patch" >/dev/null 2>&1 && echo yes || echo no)
    else
        patch_present=$(git -C "$crate_dir" apply --reverse --check "$patch" >/dev/null 2>&1 && echo yes || echo no)
    fi
    if [[ "$patch_present" != yes ]]; then
        echo "patched $name cache does not contain the expected patch; move $cache_dir aside and retry" >&2
        exit 1
    fi
    patched_crate_dir="$crate_dir"
    patched_cache_dir="$cache_dir"
}

fetch_patched_crate rmcp 3.9.0 \
    d24a7e92f4bcaa36b97fa93c4fa7ca8f3e669eced949345b3462dba333c7f909 \
    "$repo_root/patches/rmcp-3.9.0-task-subscriptions.patch" peri-rmcp-patches
crate_dir="$patched_crate_dir"
config_file="$patched_cache_dir/cargo-config.toml"

# Hyper's default DNS resolver uses spawn_blocking, unavailable on Emscripten.
# The target-specific patch routes hostname lookups through Tokio's async DNS fd.
fetch_patched_crate hyper-util 0.1.21 \
    ddc03d96684f9226b8a787cdb71488417b53ab5ea8fdb1dac946cb9431cc8bff \
    "$repo_root/patches/hyper-util-0.1.21-emscripten-dns.patch" peri-hyper-util-patches
hyper_crate_dir="$patched_crate_dir"

# turso_serverless hardcodes reqwest as the network primitive of its
# SQL-over-HTTP driver. The patch adds a `fetch` executor behind the
# `wasm-fetch` feature so the store can also run in hosts without POSIX
# sockets (the browser); the wire protocol, error shape and Send contract are
# unchanged.
fetch_patched_crate turso_serverless 0.1.3 \
    4548bc9f685877497b6a74c4da874a72e03cc8306e77ac812fd6bd53d0ff803e \
    "$repo_root/patches/turso-serverless-0.1.3-wasm-fetch.patch" peri-turso-patches
turso_crate_dir="$patched_crate_dir"

# ratatui-kit's render loop polled component state before terminal input, so
# a continuously updating UI starved keyboard input. The patch polls input
# first, paces state-driven redraws and accepts a caller-provided terminal.
fetch_patched_crate ratatui-kit 0.12.0 \
    92590db66a9afab25124be245ab904af31b5b8a396aa82a336ca5268eb1cb20d \
    "$repo_root/patches/ratatui-kit-0.12.0-input-first.patch" peri-ratatui-kit-patches
ratatui_kit_crate_dir="$patched_crate_dir"

python_bin=""
# `command -v` 会命中目录（如 emsdk 根下的 python/），也可能命中未配置版本的
# mise shim；两者都不可执行。逐个探测，优先 python3，最后回退系统解释器。
for candidate in python3 python /usr/bin/python3; do
    path="$(command -v "$candidate" 2>/dev/null || true)"
    if [[ -n "$path" && -f "$path" && -x "$path" ]] &&
       "$candidate" -c 'import sys' >/dev/null 2>&1; then
        python_bin="$candidate"
        break
    fi
done
if [[ -z "$python_bin" ]]; then
    echo "python3 is required to generate the patched Cargo config" >&2
    exit 1
fi
cargo_crate_dir="$crate_dir"
hyper_cargo_crate_dir="$hyper_crate_dir"
turso_cargo_crate_dir="$turso_crate_dir"
ratatui_kit_cargo_crate_dir="$ratatui_kit_crate_dir"
cargo_config_file="$config_file"
if command -v cygpath >/dev/null 2>&1; then
    cargo_crate_dir="$(cygpath -w "$crate_dir")"
    hyper_cargo_crate_dir="$(cygpath -w "$hyper_crate_dir")"
    turso_cargo_crate_dir="$(cygpath -w "$turso_crate_dir")"
    ratatui_kit_cargo_crate_dir="$(cygpath -w "$ratatui_kit_crate_dir")"
    # Git Bash launches a native cargo.exe, which needs the config path in the
    # same Windows form as the patched crate paths inside that config.
    cargo_config_file="$(cygpath -w "$config_file")"
fi
"$python_bin" - "$cargo_crate_dir" "$hyper_cargo_crate_dir" "$turso_cargo_crate_dir" "$ratatui_kit_cargo_crate_dir" "$config_file" <<'PY'
import json
import pathlib
import sys

pathlib.Path(sys.argv[5]).write_text(
    '[patch.crates-io]\n'
    + 'rmcp = { path = ' + json.dumps(sys.argv[1]) + ' }\n'
    + 'hyper-util = { path = ' + json.dumps(sys.argv[2]) + ' }\n'
    + 'turso_serverless = { path = ' + json.dumps(sys.argv[3]) + ' }\n'
    + 'ratatui-kit = { path = ' + json.dumps(sys.argv[4]) + ' }\n'
    + 'mio = { git = "https://github.com/guybedford/mio", tag = "1.2.3-cf.emscripten" }\n'
    + 'tokio = { git = "https://github.com/guybedford/tokio", tag = "1.53.1-cf.emscripten" }\n'
)
PY

# Keep the caller's directory: dev.sh uses it as the TUI workspace.
if [[ "$1" == "--cross" ]]; then
    shift
    # cross 0.2.5 parses its own argv and takes the first non-flag token as the
    # subcommand. `--config <path>` is not a cross flag, so the path itself
    # became that token: the subcommand degraded to `Other`, cross silently
    # skipped the container, and the host fallback could not link non-host
    # targets. Pass the config as a single trailing `--config=<path>` token so
    # the subcommand stays the first positional argument, and mirror the patch
    # cache into the container at the same absolute paths so the paths inside
    # the config resolve there as well.
    # `--config=` only reaches the in-container cargo: cross also runs one
    # host-side `cargo metadata` before building, without it. Callers that
    # build `--locked` must therefore expose the same patch through cargo's
    # user-level config chain ($CARGO_HOME/config.toml); see the Linux release
    # job.
    export CROSS_CONTAINER_OPTS="-v \"${repo_root}/target:${repo_root}/target\" ${CROSS_CONTAINER_OPTS:-}"
    exec cross "$@" "--config=$cargo_config_file"
fi
if [[ "$1" == "clippy" ]]; then
    shift
    # cargo-clippy is an external subcommand: it does not inherit Cargo's
    # leading --config flag, so pass the patch config to clippy itself.
    exec cargo clippy --config "$cargo_config_file" "$@"
fi
if [[ "$1" == "nextest" ]]; then
    shift
    # `cargo nextest` is an external subcommand with the same problem as clippy:
    # the leading `cargo --config` never reaches the `cargo metadata` / build
    # invocations that cargo-nextest spawns internally. nextest 0.9.35+ documents
    # that its own `--config` is handed through to Cargo, so pass the patch
    # config explicitly after the nextest subcommand.
    #
    # Only `run` and `list` take `--config`; other subcommands (show-config,
    # archive, ...) are forwarded untouched so nextest keeps its own argv.
    subcommand="${1:-}"
    case "$subcommand" in
        run|list)
            shift
            exec cargo nextest "$subcommand" --config "$cargo_config_file" "$@"
            ;;
        "")
            exec cargo nextest
            ;;
        *)
            exec cargo nextest "$subcommand" "$@"
            ;;
    esac
fi
exec cargo --config "$cargo_config_file" "$@"
