#!/usr/bin/env bash
# Shared helpers for staged quality gate/fixer (S5, ns-822).
# Sourced by scripts/check-staged-quality.sh and scripts/fix-staged-quality.sh.

classify_shebang() {
    local line="${1%$'\r'}"
    if [[ "$line" =~ ^#!/(bin|usr/bin)/bash([[:space:]]|$) ]]; then
        printf 'bash'
        return 0
    fi
    if [[ "$line" =~ ^#!/usr/bin/env[[:space:]]+(-S[[:space:]]+)?bash([[:space:]]|$) ]]; then
        printf 'bash'
        return 0
    fi
    if [[ "$line" =~ ^#!/(bin|usr/bin)/sh([[:space:]]|$) ]]; then
        printf 'sh'
        return 0
    fi
    if [[ "$line" =~ ^#!/usr/bin/env[[:space:]]+(-S[[:space:]]+)?sh([[:space:]]|$) ]]; then
        printf 'sh'
        return 0
    fi
    printf ''
}

sq_is_data_artifact_path() {
    case "$1" in
        *.map|*.lock|*.toml|*.png|*.jpg|*.jpeg|*.gif|*.webp|*.ico|*.woff|*.woff2|*.ttf|*.wasm|*.rlib|*.rmeta|*.d|dist/*|*/dist/*) return 0 ;;
    esac
    return 1
}
