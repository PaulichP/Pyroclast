#!/bin/sh
# Pyroclast one-command installer for Linux (x86_64).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/PaulichP/Pyroclast/main/install.sh | sh
#
# Environment overrides:
#   PYROCLAST_REPO        GitHub owner/repo (default below)
#   PYROCLAST_VERSION     exact release tag, e.g. v0.7.6-test.1
#   PYROCLAST_PRERELEASE  1 to include prereleases when picking the newest release
#   PYROCLAST_FEED        base URL with SHA256SUMS.txt and archives (overrides repo/version;
#                         https:// everywhere, or http://127.0.0.1 / http://localhost for tests)
#   PYROCLAST_DATA_DIR    default: ${XDG_DATA_HOME:-$HOME/.local/share}/pyroclast
#   PYROCLAST_BIN_DIR     default: $HOME/.local/bin
#   PYROCLAST_CHIP        manual target override, e.g. gfx1100, gfx110x, all
#   PYROCLAST_NO_MODIFY_PATH  accepted; on Linux shell rc files are never modified anyway
#
# Everything executable lives in main(), called on the very last line, so a
# truncated download piped to sh cannot run half an installer.

set -eu

DEFAULT_REPO="PaulichP/Pyroclast"

main() {
    die() {
        printf 'Error: %s\n' "$*" >&2
        exit 1
    }
    warn() {
        printf 'Warning: %s\n' "$*" >&2
    }
    info() {
        printf '%s\n' "$*"
    }

    # ------------------------------------------------------------------
    # Environment and paths
    # ------------------------------------------------------------------
    repo="${PYROCLAST_REPO:-$DEFAULT_REPO}"
    version_override="${PYROCLAST_VERSION:-}"
    prerelease="${PYROCLAST_PRERELEASE:-0}"
    feed_env="${PYROCLAST_FEED:-}"
    chip_override="${PYROCLAST_CHIP:-}"
    no_modify_path="${PYROCLAST_NO_MODIFY_PATH:-0}" # Windows-only knob; never touch rc files here

    if [ -n "${PYROCLAST_DATA_DIR:-}" ]; then
        data_dir="$PYROCLAST_DATA_DIR"
    else
        [ -n "${HOME:-}" ] || die "HOME is not set; set PYROCLAST_DATA_DIR and PYROCLAST_BIN_DIR."
        data_dir="${XDG_DATA_HOME:-$HOME/.local/share}/pyroclast"
    fi
    if [ -n "${PYROCLAST_BIN_DIR:-}" ]; then
        bin_dir="$PYROCLAST_BIN_DIR"
    else
        [ -n "${HOME:-}" ] || die "HOME is not set; set PYROCLAST_BIN_DIR."
        bin_dir="$HOME/.local/bin"
    fi

    # Strip trailing slashes so paths and install.json stay tidy.
    strip_slashes() {
        _p="$1"
        while [ "$_p" != "/" ] && [ "${_p%/}" != "$_p" ]; do
            _p="${_p%/}"
        done
        printf '%s' "$_p"
    }
    data_dir="$(strip_slashes "$data_dir")"
    bin_dir="$(strip_slashes "$bin_dir")"
    [ -n "$data_dir" ] || die "PYROCLAST_DATA_DIR is empty."
    [ -n "$bin_dir" ] || die "PYROCLAST_BIN_DIR is empty."
    case "$data_dir" in
        /*) ;;
        *) data_dir="$PWD/$data_dir" ;;
    esac
    case "$bin_dir" in
        /*) ;;
        *) bin_dir="$PWD/$bin_dir" ;;
    esac

    # ------------------------------------------------------------------
    # Platform and required tools
    # ------------------------------------------------------------------
    os_name="$(uname -s 2>/dev/null || printf unknown)"
    [ "$os_name" = "Linux" ] || die "Unsupported operating system '$os_name': this installer supports Linux x86_64 only. On Windows use install.ps1."
    arch_name="$(uname -m 2>/dev/null || printf unknown)"
    case "$arch_name" in
        x86_64|amd64) ;;
        *) die "Unsupported architecture '$arch_name': Pyroclast Linux builds are x86_64 only." ;;
    esac

    command -v curl >/dev/null 2>&1 || die "curl is required but was not found in PATH."
    command -v tar >/dev/null 2>&1 || die "tar is required but was not found in PATH."

    sha_tool=""
    if command -v sha256sum >/dev/null 2>&1; then
        sha_tool="sha256sum"
    elif command -v shasum >/dev/null 2>&1; then
        sha_tool="shasum"
    elif command -v openssl >/dev/null 2>&1; then
        sha_tool="openssl"
    else
        die "No SHA-256 tool found. Install sha256sum (coreutils), shasum, or openssl."
    fi

    if ! tmp="$(mktemp -d 2>/dev/null)"; then
        if ! tmp="$(mktemp -d -t pyroclast-install 2>/dev/null)"; then
            die "Could not create a temporary directory."
        fi
    fi
    [ -n "$tmp" ] || die "Could not create a temporary directory."
    trap 'rm -rf "$tmp"' EXIT INT TERM

    # ------------------------------------------------------------------
    # Chip family mapping and helpers
    # ------------------------------------------------------------------
    family_for() {
        case "$1" in
            gfx1030|gfx1031|gfx1032) printf 'gfx103x' ;;
            gfx1100|gfx1101|gfx1102|gfx1103) printf 'gfx110x' ;;
            gfx1150|gfx1151|gfx1152|gfx1153) printf 'gfx115x' ;;
            gfx1200|gfx1201) printf 'gfx120x' ;;
            *) printf 'all' ;;
        esac
    }

    is_safe_name() {
        case "$1" in
            ""|*/*|*..*|*[!A-Za-z0-9._+-]*) return 1 ;;
            *) return 0 ;;
        esac
    }

    # Same formula as src/ui/pc.rs: major = v / 10000, minor = v / 100 % 100,
    # step = v % 100, formatted as gfx%d%x%x. Among nodes with a non-zero
    # gfx_target_version, take the one with the largest local_mem_size.
    kfd_chip_from_sysfs() {
        _sysroot="${SYS_ROOT:-}"
        _best_chip=""
        _best_mem=0
        _found_node=0
        for _props in "$_sysroot"/sys/class/kfd/kfd/topology/nodes/*/properties; do
            [ -f "$_props" ] || continue
            _v="$(awk '$1 == "gfx_target_version" { print $2; exit }' "$_props" 2>/dev/null || true)"
            case "${_v:-}" in
                ''|*[!0-9]*) _v=0 ;;
            esac
            [ "$_v" -gt 0 ] 2>/dev/null || continue
            _mem="$(awk '$1 == "local_mem_size" { print $2; exit }' "$_props" 2>/dev/null || true)"
            case "${_mem:-}" in
                ''|*[!0-9]*) _mem=0 ;;
            esac
            _chip="$(printf 'gfx%d%x%x' "$((_v / 10000))" "$(((_v / 100) % 100))" "$((_v % 100))")"
            if [ "$_found_node" -eq 0 ] || [ "$_mem" -gt "$_best_mem" ]; then
                _best_chip="$_chip"
                _best_mem="$_mem"
                _found_node=1
            fi
        done
        if [ -n "$_best_chip" ]; then
            printf '%s' "$_best_chip"
        fi
    }

    # Best-effort fallback when sysfs is unavailable: amdgpu-arch, offload-arch,
    # or rocminfo. Prefer a chip Pyroclast builds kernels for.
    chip_from_tool_output() {
        awk '
            {
                gsub(/\r/, "")
                n = split($0, parts, /[ \t]+/)
                for (i = 1; i <= n; i++) {
                    c = parts[i]
                    sub(/:.*/, "", c)
                    if (c ~ /^gfx[0-9a-f]+$/) {
                        if (c ~ /^gfx(103[0-2]|110[0-3]|115[0-3]|120[01])$/) {
                            print c
                            exit
                        }
                        if (first == "") first = c
                    }
                }
            }
            END { if (first != "") print first }
        '
    }

    detect_chip() {
        _chip="$(kfd_chip_from_sysfs)"
        if [ -n "$_chip" ]; then
            printf '%s' "$_chip"
            return 0
        fi
        # Tool fallback is for real hosts only. With SYS_ROOT set, the caller
        # is simulating sysfs (tests), so keep the result deterministic.
        if [ -z "${SYS_ROOT:-}" ]; then
            for _tool in amdgpu-arch offload-arch; do
                if command -v "$_tool" >/dev/null 2>&1; then
                    _raw="$("$_tool" </dev/null 2>/dev/null || true)"
                    _chip="$(printf '%s\n' "$_raw" | chip_from_tool_output)"
                    if [ -n "$_chip" ]; then
                        printf '%s' "$_chip"
                        return 0
                    fi
                fi
            done
            if command -v rocminfo >/dev/null 2>&1; then
                _raw="$(rocminfo </dev/null 2>/dev/null || true)"
                _chip="$(printf '%s\n' "$_raw" | chip_from_tool_output)"
                if [ -n "$_chip" ]; then
                    printf '%s' "$_chip"
                    return 0
                fi
            fi
        fi
        return 0
    }

    if [ -n "$chip_override" ]; then
        is_safe_name "$chip_override" || die "Invalid PYROCLAST_CHIP value: $chip_override"
        chip="$chip_override"
        chip_source="PYROCLAST_CHIP"
    else
        chip="$(detect_chip)"
        if [ -n "$chip" ] && ! is_safe_name "$chip"; then
            chip=""
        fi
        chip_source="detected"
    fi

    # ------------------------------------------------------------------
    # Curl helper: HTTPS-only for remote URLs; plain HTTP only for loopback
    # ------------------------------------------------------------------
    curl_mode="https"
    curl_fetch() {
        _url="$1"
        _out="$2"
        if [ "$curl_mode" = "local" ]; then
            curl -fsSL --proto =http,https --proto-redir =http,https \
                -A "pyroclast-installer" -o "$_out" "$_url"
        else
            curl -fsSL --proto =https --proto-redir =https \
                -A "pyroclast-installer" -o "$_out" "$_url"
        fi
    }

    feed=""
    resolved_tag=""
    if [ -n "$feed_env" ]; then
        # PYROCLAST_FEED overrides PYROCLAST_REPO / PYROCLAST_VERSION.
        case "$feed_env" in
            *[[:space:]]*) die "PYROCLAST_FEED contains whitespace." ;;
            *@*) die "PYROCLAST_FEED must not contain userinfo '@'." ;;
        esac
        case "$feed_env" in
            https://?*) curl_mode="https" ;;
            http://127.0.0.1|http://127.0.0.1:*|http://127.0.0.1/*) curl_mode="local" ;;
            http://localhost|http://localhost:*|http://localhost/*) curl_mode="local" ;;
            http://*)
                die "PYROCLAST_FEED must use https:// for remote URLs (plain http is allowed only for 127.0.0.1 or localhost)."
                ;;
            *) die "PYROCLAST_FEED must start with https:// (or http://127.0.0.1 / http://localhost for local testing)." ;;
        esac
        feed="$(strip_slashes "$feed_env")"
    else
        case "$repo" in
            */*/*|/*|*/|*[[:space:]]*) die "Invalid PYROCLAST_REPO value: $repo (expected owner/name)." ;;
            */*) ;;
            *) die "Invalid PYROCLAST_REPO value: $repo (expected owner/name)." ;;
        esac
        curl_mode="https"

        if [ -n "$version_override" ]; then
            resolved_tag="$version_override"
        else
            if [ "$prerelease" = "1" ]; then
                api_url="https://api.github.com/repos/$repo/releases?per_page=1"
            else
                api_url="https://api.github.com/repos/$repo/releases/latest"
            fi
            if ! curl -fsSL --proto =https --proto-redir =https \
                -H "Accept: application/vnd.github+json" \
                -H "User-Agent: pyroclast-installer" \
                -o "$tmp/release.json" "$api_url"; then
                die "Could not resolve the newest release of $repo. Set PYROCLAST_VERSION (or PYROCLAST_FEED) and try again."
            fi
            resolved_tag="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$tmp/release.json" | head -n 1)"
            [ -n "$resolved_tag" ] || die "Could not read tag_name from GitHub release metadata for $repo. Set PYROCLAST_VERSION and try again."
        fi
        is_safe_name "$resolved_tag" || die "Invalid release tag: $resolved_tag"
        feed="https://github.com/$repo/releases/download/$resolved_tag"
    fi

    # ------------------------------------------------------------------
    # Fetch and parse SHA256SUMS.txt
    # ------------------------------------------------------------------
    sums_file="$tmp/SHA256SUMS.txt"
    info "Fetching $feed/SHA256SUMS.txt"
    if ! curl_fetch "$feed/SHA256SUMS.txt" "$sums_file"; then
        die "Could not download SHA256SUMS.txt from $feed/SHA256SUMS.txt."
    fi
    [ -s "$sums_file" ] || die "SHA256SUMS.txt from $feed is empty."

    # Split a sums line "<64-hex>  <filename>" into _parsed_sha/_parsed_name.
    # Leaves whitespace in the filename intact so validation can reject it.
    parse_sums_line() {
        _p_line="$1"
        [ -n "$_p_line" ] || return 1
        _p_sha="${_p_line%% *}"
        [ "$_p_sha" != "$_p_line" ] || return 1
        [ -n "$_p_sha" ] || return 1
        _p_rest="${_p_line#* }"
        while [ "${_p_rest# }" != "$_p_rest" ]; do
            _p_rest="${_p_rest# }"
        done
        [ -n "$_p_rest" ] || return 1
        _parsed_sha="$_p_sha"
        _parsed_name="$_p_rest"
        return 0
    }

    AVAILABLE_TARGETS=""
    while IFS= read -r _sum_line || [ -n "$_sum_line" ]; do
        parse_sums_line "$_sum_line" || continue
        _name="$_parsed_name"
        case "$_name" in
            pyroclast-*-linux-x86_64-*.tar.gz) ;;
            *) continue ;;
        esac
        _rest="${_name#pyroclast-}"
        _tail="${_rest##*-linux-x86_64-}"
        _tgt="${_tail%.tar.gz}"
        case "$_tgt" in
            ""|*/*|*..*|*[!A-Za-z0-9._+-]*) continue ;;
        esac
        case "|$AVAILABLE_TARGETS|" in
            *"|$_tgt|"*) ;;
            *) AVAILABLE_TARGETS="${AVAILABLE_TARGETS:+$AVAILABLE_TARGETS, }$_tgt" ;;
        esac
    done < "$sums_file"

    RESOLVED_ASSET=""
    RESOLVED_COUNT=0
    resolve_asset_for_target() {
        _resolve_target="$1"
        RESOLVED_ASSET=""
        RESOLVED_COUNT=0
        while IFS= read -r _resolve_line || [ -n "$_resolve_line" ]; do
            parse_sums_line "$_resolve_line" || continue
            case "$_parsed_name" in
                pyroclast-*-linux-x86_64-"$_resolve_target".tar.gz)
                    RESOLVED_COUNT=$((RESOLVED_COUNT + 1))
                    if [ "$RESOLVED_COUNT" -eq 1 ]; then
                        RESOLVED_ASSET="$_parsed_name"
                    fi
                    ;;
            esac
        done < "$sums_file"
    }

    # Ordered target candidates: exact chip, then family, then all. With no
    # chip, only "all" is acceptable: never silently pick a GPU-specific build.
    if [ -n "$chip" ]; then
        chip_family="$(family_for "$chip")"
        candidates="$chip"
        case " $candidates " in
            *" $chip_family "*) ;;
            *) candidates="$candidates $chip_family" ;;
        esac
        case " $candidates " in
            *" all "*) ;;
            *) candidates="$candidates all" ;;
        esac
    else
        candidates="all"
    fi

    selected_asset=""
    selected_target=""
    for _cand in $candidates; do
        resolve_asset_for_target "$_cand"
        if [ "$RESOLVED_COUNT" -eq 1 ]; then
            selected_asset="$RESOLVED_ASSET"
            selected_target="$_cand"
            break
        fi
        if [ "$RESOLVED_COUNT" -gt 1 ]; then
            die "SHA256SUMS.txt lists more than one Linux archive for target '$_cand'."
        fi
    done

    if [ -z "$selected_asset" ]; then
        if [ -n "$chip" ]; then
            die "No Linux archive/checksum entry for $chip_source '$chip' (tried targets: $candidates) in SHA256SUMS.txt. Available targets: ${AVAILABLE_TARGETS:-none}. Set PYROCLAST_CHIP or choose a release with a matching build."
        else
            # Even when SHA256SUMS.txt has only one GPU-specific archive, do
            # not guess: it could be the wrong GPU family.
            die "No pyroclast-*-linux-x86_64-all.tar.gz archive/checksum entry found in SHA256SUMS.txt and no GPU chip was detected. Available targets: ${AVAILABLE_TARGETS:-none}. Set PYROCLAST_CHIP (for example gfx1100) to choose one."
        fi
    fi

    # Security check: selected archive name must be a plain filename.
    is_safe_name "$selected_asset" || die "Refusing unsafe archive filename from SHA256SUMS.txt: $selected_asset"
    case "$selected_asset" in
        pyroclast-*-linux-x86_64-*.tar.gz) ;;
        *) die "Unexpected Linux archive name in SHA256SUMS.txt: $selected_asset" ;;
    esac
    asset_rest="${selected_asset#pyroclast-}"
    asset_suffix="-linux-x86_64-$selected_target.tar.gz"
    case "$asset_rest" in
        *"$asset_suffix") ;;
        *) die "Unexpected Linux archive name in SHA256SUMS.txt: $selected_asset" ;;
    esac
    asset_tag="${asset_rest%$asset_suffix}"
    is_safe_name "$asset_tag" || die "Refusing unsafe release tag in archive filename: $selected_asset"
    if [ -z "$feed_env" ] && [ -n "$resolved_tag" ] && [ "$asset_tag" != "$resolved_tag" ]; then
        die "Release archive '$selected_asset' does not match resolved tag '$resolved_tag'."
    fi
    if [ -n "$resolved_tag" ] && [ -n "$feed_env" ]; then
        : # feed overrides PYROCLAST_VERSION; version comes from the archive name
    fi
    version="$asset_tag"

    # ------------------------------------------------------------------
    # Look up and validate the checksum before downloading anything
    # ------------------------------------------------------------------
    selected_sha=""
    sha_matches=0
    while IFS= read -r _ck_line || [ -n "$_ck_line" ]; do
        parse_sums_line "$_ck_line" || continue
        if [ "$_parsed_name" = "$selected_asset" ]; then
            selected_sha="$_parsed_sha"
            sha_matches=$((sha_matches + 1))
        fi
    done < "$sums_file"

    [ "$sha_matches" -gt 0 ] || die "No SHA-256 checksum found for $selected_asset in SHA256SUMS.txt; refusing to install unverified files."
    [ "$sha_matches" -eq 1 ] || die "More than one SHA-256 checksum found for $selected_asset in SHA256SUMS.txt."
    case "$selected_sha" in
        *[!0-9a-fA-F]*) die "Malformed SHA-256 checksum for $selected_asset in SHA256SUMS.txt." ;;
    esac
    [ "${#selected_sha}" -eq 64 ] || die "Malformed SHA-256 checksum for $selected_asset in SHA256SUMS.txt (expected 64 hex characters)."

    # ------------------------------------------------------------------
    # Download, verify, extract
    # ------------------------------------------------------------------
    archive="$tmp/archive.tar.gz"
    info "Downloading $selected_asset"
    if ! curl_fetch "$feed/$selected_asset" "$archive"; then
        die "Could not download $feed/$selected_asset."
    fi

    if [ "$sha_tool" = "sha256sum" ]; then
        actual_sha="$(sha256sum "$archive" | awk '{print $1}')"
    elif [ "$sha_tool" = "shasum" ]; then
        actual_sha="$(shasum -a 256 "$archive" | awk '{print $1}')"
    else
        actual_sha="$(openssl dgst -sha256 "$archive" | awk '{print $NF}')"
    fi
    actual_sha="$(printf '%s' "$actual_sha" | tr '[:upper:]' '[:lower:]')"
    expected_sha="$(printf '%s' "$selected_sha" | tr '[:upper:]' '[:lower:]')"
    if [ "$actual_sha" != "$expected_sha" ]; then
        die "SHA-256 mismatch for $selected_asset: expected $expected_sha, got $actual_sha. Refusing to install."
    fi
    info "Verified SHA-256 for $selected_asset"

    tar_list="$tmp/tar-list.txt"
    tar -tzf "$archive" > "$tar_list" 2>/dev/null || die "Could not read archive $selected_asset (not a valid .tar.gz)."
    while IFS= read -r _entry || [ -n "$_entry" ]; do
        case "$_entry" in
            ""|"."|"./") continue ;;
            /*) die "Refusing archive with absolute path: $_entry" ;;
            ..|../*|*/../*|*/..) die "Refusing archive with unsafe path: $_entry" ;;
        esac
    done < "$tar_list"

    extract_dir="$tmp/extract"
    mkdir -p "$extract_dir"
    tar -xzf "$archive" -C "$extract_dir" || die "Could not extract $selected_asset."
    staged_binary="$extract_dir/pyroclast"
    if [ ! -f "$staged_binary" ] || [ -L "$staged_binary" ]; then
        die "Archive $selected_asset does not contain a regular executable 'pyroclast' at its root."
    fi

    # ------------------------------------------------------------------
    # Atomic install: binary, symlink, install.json
    # ------------------------------------------------------------------
    mkdir -p "$data_dir/bin" "$bin_dir" || die "Could not create installation directories."
    staged_final="$data_dir/bin/.pyroclast.tmp.$$"
    if ! cp "$staged_binary" "$staged_final"; then
        rm -f "$staged_final"
        die "Could not stage the Pyroclast binary in $data_dir/bin."
    fi
    if ! chmod 0755 "$staged_final"; then
        rm -f "$staged_final"
        die "Could not set permissions on the staged Pyroclast binary."
    fi
    if ! mv -f "$staged_final" "$data_dir/bin/pyroclast"; then
        rm -f "$staged_final"
        die "Could not install the Pyroclast binary to $data_dir/bin/pyroclast."
    fi

    installed_bin="$data_dir/bin/pyroclast"
    if [ "$bin_dir/pyroclast" != "$installed_bin" ]; then
        if [ -d "$bin_dir/pyroclast" ] && [ ! -L "$bin_dir/pyroclast" ]; then
            die "$bin_dir/pyroclast is a directory; remove it or set PYROCLAST_BIN_DIR."
        fi
        if ! ln -sfn "$installed_bin" "$bin_dir/pyroclast"; then
            die "Could not create symlink $bin_dir/pyroclast -> $installed_bin."
        fi
    fi

    json_escape() {
        printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g' | tr -d '\n'
    }
    version_esc="$(json_escape "$version")"
    repo_esc="$(json_escape "$repo")"
    feed_esc="$(json_escape "$feed")"
    target_esc="$(json_escape "$selected_target")"
    asset_esc="$(json_escape "$selected_asset")"

    json_tmp="$data_dir/.install.json.tmp.$$"
    if ! cat > "$json_tmp" <<EOF
{
  "version": "$version_esc",
  "repo": "$repo_esc",
  "feed": "$feed_esc",
  "target": "$target_esc",
  "asset": "$asset_esc",
  "managed": true
}
EOF
    then
        rm -f "$json_tmp"
        die "Could not write $json_tmp."
    fi
    if ! mv -f "$json_tmp" "$data_dir/install.json"; then
        rm -f "$json_tmp"
        die "Could not write $data_dir/install.json."
    fi

    # ------------------------------------------------------------------
    # Verify the installed binary can report its version (non-fatal)
    # ------------------------------------------------------------------
    if version_output="$("$installed_bin" --version 2>&1)"; then
        first_line="$(printf '%s\n' "$version_output" | head -n 1)"
        info "Verified: $first_line"
    else
        warn "Could not run '$installed_bin --version' (non-fatal): $version_output"
    fi

    # ------------------------------------------------------------------
    # Friendly HIP runtime note (do not download here; Pyroclast does that
    # on first run when it needs the minimal runtime).
    # ------------------------------------------------------------------
    has_hip_runtime() {
        for _f in \
            "$data_dir/rocm/lib"/libamdhip64.so* \
            /usr/lib/libamdhip64.so* \
            /usr/lib64/libamdhip64.so* \
            /usr/lib/x86_64-linux-gnu/libamdhip64.so* \
            /opt/rocm/lib/libamdhip64.so* \
            /opt/rocm/lib64/libamdhip64.so*
        do
            [ -e "$_f" ] && return 0
        done
        return 1
    }
    if ! has_hip_runtime; then
        info "Note: No system HIP runtime was found; Pyroclast will download the minimal HIP runtime on first run."
    fi

    # Never edit shell rc files: just print a hint if BIN_DIR is not on PATH.
    case ":${PATH:-}:" in
        *":$bin_dir:"*) ;;
        *)
            info "Note: $bin_dir is not in your PATH. Add it with: export PATH=\"$bin_dir:\$PATH\""
            ;;
    esac

    printf 'Installed. Run: pyroclast\n'
}

main "$@"
