#!/usr/bin/env sh
# TextCAS CLI one-line installer
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/DonYum/TextCAS/main/install.sh | sh
#
# Optional environment variables:
#   TEXTCAS_VERSION       Release tag to install (e.g. v0.1.0; defaults to latest)
#   TEXTCAS_INSTALL_DIR   Destination directory (defaults to ~/.local/bin)
#   TEXTCAS_REPO          GitHub owner/repo (defaults to DonYum/TextCAS)
#   TEXTCAS_DOWNLOAD_URL  Override base download URL (for mirrors or local testing)

set -eu

REPO="${TEXTCAS_REPO:-DonYum/TextCAS}"
VERSION="${TEXTCAS_VERSION:-}"
INSTALL_DIR="${TEXTCAS_INSTALL_DIR:-${HOME}/.local/bin}"
DOWNLOAD_URL="${TEXTCAS_DOWNLOAD_URL:-}"

log() {
    printf '%s\n' "$*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command '$1' not found in PATH"
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)
            case "$arch" in
                x86_64|amd64) printf '%s' "x86_64-unknown-linux-musl" ;;
                aarch64|arm64) printf '%s' "aarch64-unknown-linux-musl" ;;
                *) err "unsupported Linux architecture: $arch" ;;
            esac
            ;;
        Darwin)
            case "$arch" in
                arm64|aarch64) printf '%s' "aarch64-apple-darwin" ;;
                x86_64|amd64) printf '%s' "x86_64-apple-darwin" ;;
                *) err "unsupported macOS architecture: $arch" ;;
            esac
            ;;
        *)
            err "unsupported operating system: $os (on Windows, download the .zip archive from GitHub Releases or run 'cargo install')"
            ;;
    esac
}

download() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$dest"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        err "either 'curl' or 'wget' is required to download TextCAS"
    fi
}

resolve_latest_version() {
    if command -v curl >/dev/null 2>&1; then
        effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
        tag="${effective##*/}"
        if [ -n "$tag" ] && [ "$tag" != "latest" ] && [ "$tag" != "releases" ]; then
            printf '%s' "$tag"
            return 0
        fi
    fi

    tmp_json="$(mktemp)"
    download "https://api.github.com/repos/${REPO}/releases/latest" "$tmp_json"
    tag="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$tmp_json" | head -n 1)"
    rm -f "$tmp_json"
    if [ -z "$tag" ]; then
        err "could not determine latest release tag for ${REPO}; set TEXTCAS_VERSION explicitly"
    fi
    printf '%s' "$tag"
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        err "neither 'sha256sum' nor 'shasum' found; cannot verify archive checksum"
    fi
}

main() {
    need_cmd uname
    need_cmd tar
    need_cmd mktemp

    target="$(detect_target)"

    if [ -z "$VERSION" ]; then
        if [ -n "$DOWNLOAD_URL" ]; then
            err "TEXTCAS_VERSION must be set when using TEXTCAS_DOWNLOAD_URL"
        fi
        VERSION="$(resolve_latest_version)"
    fi

    archive="textcas-${VERSION}-${target}.tar.gz"
    if [ -n "$DOWNLOAD_URL" ]; then
        base_url="${DOWNLOAD_URL%/}"
    else
        base_url="https://github.com/${REPO}/releases/download/${VERSION}"
    fi

    tmp_dir="$(mktemp -d)"
    trap 'rm -rf "$tmp_dir"' EXIT INT TERM

    archive_path="${tmp_dir}/${archive}"
    sums_path="${tmp_dir}/SHA256SUMS.txt"

    log "Downloading ${archive}..."
    download "${base_url}/${archive}" "$archive_path"
    log "Downloading SHA256SUMS.txt..."
    download "${base_url}/SHA256SUMS.txt" "$sums_path"

    expected="$(awk -v file="$archive" '$2 == file || $2 == ("*" file) { print $1; exit }' "$sums_path")"
    if [ -z "$expected" ]; then
        err "checksum entry for '${archive}' not found in SHA256SUMS.txt"
    fi

    actual="$(sha256_file "$archive_path")"
    if [ "$expected" != "$actual" ]; then
        err "SHA-256 checksum mismatch for ${archive}: expected ${expected}, got ${actual}"
    fi
    log "Checksum verified (${actual})."

    extract_dir="${tmp_dir}/extract"
    mkdir -p "$extract_dir"
    tar -xzf "$archive_path" -C "$extract_dir"

    bin_src=""
    if [ -f "${extract_dir}/textcas" ]; then
        bin_src="${extract_dir}/textcas"
    else
        bin_src="$(find "$extract_dir" -type f -name textcas | head -n 1)"
    fi
    if [ -z "$bin_src" ] || [ ! -f "$bin_src" ]; then
        err "extracted archive did not contain 'textcas' binary"
    fi

    mkdir -p "$INSTALL_DIR"
    cp "$bin_src" "${INSTALL_DIR}/textcas"
    chmod 755 "${INSTALL_DIR}/textcas"

    log "Installed textcas ${VERSION} (${target}) to ${INSTALL_DIR}/textcas"

    case ":${PATH:-}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            log ""
            log "Note: '${INSTALL_DIR}' is not in your PATH. Add it with:"
            log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac

    log ""
    log "Quickstart:"
    log "  textcas init"
    log "  textcas put charter.md --file ./charter.md -m \"initial\""
    log "  textcas log charter.md"
}

main "$@"
