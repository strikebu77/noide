#!/bin/sh

# Keep the installer in a function so a truncated download cannot start it.
main() (
    set -eu

    if [ "$#" -gt 0 ]; then
        if [ "$#" -eq 1 ] && { [ "$1" = --help ] || [ "$1" = -h ]; }; then
            printf 'Install or update the noide macOS nightly build (commands: ni and noide).\n\nUsage: sh install.sh\nSet NOIDE_INSTALL_DIR to override ~/.local/bin.\nConfigures PATH automatically for zsh and Bash.\n'
            exit 0
        fi
        printf 'Usage: sh install.sh (or --help)\n' >&2
        exit 1
    fi

    fail() {
        printf 'noide: %s\n' "$*" >&2
        exit 1
    }

    [ "$(uname -s)" = Darwin ] || fail 'the binary installer currently supports macOS only.'
    case "$(uname -m)" in
        arm64)
            python_arch=aarch64
            python_digest=296f0903cccda15a5c9d3d8393cd2204718aeffd9b095a00f812d75c7b1c0967 ;;
        x86_64)
            python_arch=x86_64
            python_digest=bb16e167ec9e38368118ce3e43ba2c7852fea2cdba16e1852555a8997747f78a ;;
        *) fail 'supported architectures are Apple Silicon and Intel x86_64.' ;;
    esac

    for tool in curl shasum tar install mktemp mv ln readlink grep sed cat; do
        command -v "$tool" >/dev/null 2>&1 || fail "required command not found: $tool"
    done

    install_dir=${NOIDE_INSTALL_DIR:-"${HOME:?HOME must be set}/.local/bin"}
    case "$install_dir" in
        /*) ;;
        *) fail 'NOIDE_INSTALL_DIR must be an absolute path.' ;;
    esac
    [ ! -d "$install_dir/noide" ] || fail "$install_dir/noide is a directory."
    if [ -e "$install_dir/ni" ] || [ -L "$install_dir/ni" ]; then
        [ -L "$install_dir/ni" ] && [ "$(readlink "$install_dir/ni")" = noide ] ||
            fail "$install_dir/ni already exists and is not the noide shortcut."
    fi

    # Quote paths as literal shell words, including spaces, quotes and dollar signs.
    quoted_dir="'$(printf '%s' "$install_dir" | sed "s/'/'\\\\''/g")'"
    path_line="case \":\${PATH-}:\" in *:${quoted_dir}:*) ;; *) export PATH=${quoted_dir}:\"\${PATH-}\" ;; esac"
    configure_path() {
        profile=$1
        if [ ! -f "$profile" ] || ! grep -Fqx -- "$path_line" "$profile"; then
            mkdir -p "$(dirname "$profile")"
            printf '\n# noide command directory\n%s\n' "$path_line" >> "$profile" ||
                fail "installed, but could not configure PATH in $profile."
        fi
        printf 'Configured PATH in %s\n' "$profile"
    }

    temp_dir=$(mktemp -d)
    staged_binary=
    cleanup() {
        rm -rf "$temp_dir"
        if [ -n "$staged_binary" ]; then
            rm -f "$staged_binary"
        fi
    }
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    release_url=https://github.com/strikebu77/noide/releases/download/nightly
    archive=noide-macos-universal.tar.gz
    download() {
        curl --disable --fail --silent --show-error --location --retry 3 \
            --proto '=https' --proto-redir '=https' --tlsv1.2 --output "$2" "$1" ||
            fail 'download failed; check that the signed nightly release is available.'
    }

    printf 'Downloading noide nightly for macOS…\n'
    for asset in "$archive.sha256" "$archive.sha256.sigstore.json" "$archive"; do
        download "$release_url/$asset" "$temp_dir/$asset"
    done

    # This portable interpreter supports Big Sur on both architectures. Pin it
    # independently of the release and install the verifier only in this temp dir.
    python_url=https://github.com/astral-sh/python-build-standalone/releases/download/20261124
    download "$python_url/cpython-3.13.18%2B20261124-$python_arch-apple-darwin-install_only_stripped.tar.gz" "$temp_dir/python.tar.gz"
    (cd "$temp_dir" && printf '%s  python.tar.gz\n' "$python_digest" | shasum -a 256 -c) ||
        fail 'verifier runtime checksum verification failed.'
    tar -xzf "$temp_dir/python.tar.gz" -C "$temp_dir"
    python=$temp_dir/python/bin/python3

    # Locked binary wheels for CPython 3.13 on Intel and Apple Silicon macOS 11+.
    cat > "$temp_dir/verifier-requirements.txt" <<'WHEELS'
annotated-types==0.8.0 --hash=sha256:f072f4d804ea359e4eaf198b1af7a8b0943881a87f31bb764f8bf219bb9419e0
cffi==2.1.1 --hash=sha256:19ee6127ee34de7d83ce3d371ebc5ed91addbdcc39f9ab15ce4eb35a4e534971 --hash=sha256:9d2055050ea716bd38b7f7f1579c275386646b4894c155a3e2f3cd62ed41b7c6
cryptography==48.0.1 ; platform_machine == "x86_64" --hash=sha256:3e4a1a3232eef2e6c732827d5722db29a0cc8b27af2a4d865b094cf954be9ca1
cryptography==50.0.2 ; platform_machine == "arm64" --hash=sha256:fa8f5efb344d6908a1ce62f4a24e2e5780f825d6f53f5f50ec5ffacac72936cb
dnspython==2.9.2 --hash=sha256:af15f7d385a6ae2fb35a796fde2138004c8c42c7389090e2addc83e3b3340fd8
email-validator==2.4.0 --hash=sha256:4454e41c4e1c6b6caee34a1dc71d5e736791562be8fd179b02e298f796522684
id==1.6.1 --hash=sha256:f5ec41ed2629a508f5d0988eda142e190c9c6da971100612c4de9ad9f9b237ca
idna==3.20 --hash=sha256:ab7ae7122974553370f0bdb919e1a960b2cd1bc1ef0276416d896db81c14582c
markdown-it-py==4.3.0 --hash=sha256:7aa1511a46c39138de78d9eba92ce47e63124d8003fc98b3a351909e04239efa
mdurl==0.1.2 --hash=sha256:84008a41e51615a49fc9966191ff91509e3c40b939176e643fd50a5c2196b8f8
platformdirs==4.14.9 --hash=sha256:d0d3a23e7ff282cfa94b77f5a22b81030dcb68ba0430f90c74f4bd8d090782ea
pycparser==3.12 --hash=sha256:a076f3f489b39b43ed13563a1dafe42447445bec2e294154ec5c57fcdda4c85e
pydantic==2.14.4 --hash=sha256:653a2ad9f6d8858529c77c72717d0ea991d6c6837fe683246b2f4b2bbfc3fadc
pydantic-core==2.50.5 --hash=sha256:639a51931869c0594d8723b2f529c547db1aa33dc9571d001dc205d896170c08 --hash=sha256:e5d5d77a9446f44688a5ef420d92c9facac0865ef5565215db54be184ab7906f
pygments==2.21.0 --hash=sha256:2363c69b61c4a97c838da3b130dcd6468f4848992b21a82f2a63ec34377137d9
pyjwt==2.15.1 --hash=sha256:42d59d631f7768a1028a64c7ff581a9bf7519804daf91fc5b6c56e30eec5e193
rfc3161-client==1.0.9 --hash=sha256:5e619d7e28ffa3a46685923e6d6ba4ce2e74cb09a41c77995a0702cc1a533bc4 --hash=sha256:a7004edfbf1bb7ec7801978a39fa7a7fe385ca59673df90d7578079b6eba3b24
rfc8785==0.1.4 --hash=sha256:520d690b448ecf0703691c76e1a34a24ddcd4fc5bc41d589cb7c58ec651bcd48
rich==15.0.0 --hash=sha256:33bd4ef74232fb73fe9279a257718407f169c09b78a87ad3d296f548e27de0bb
securesystemslib==1.6.0 --hash=sha256:1c1aa00f058f4851f038d409c8ca4a727db854a91f07ec3a0fa047bb93e43e0e
sigstore==4.6.0 --hash=sha256:df10bc2b87b821df0922405377305b875894e6ce6007175b3eddb3bcc9b23cfa
sigstore-models==0.0.6 --hash=sha256:5201a68f4d7d0f8bec1e2f4378eb646b084c52609a4e31db8c385095fff68b2e
sigstore-rekor-types==0.0.18 --hash=sha256:b62bf38c5b1a62bc0d7fe0ee51a0709e49311d137c7880c329882a8f4b2d1d78
tuf==7.0.1 --hash=sha256:d30434bda6e079ab303fb30d1b3006d939a10ca34783b1573d61cd9b802fa45c
typing-extensions==4.16.0 --hash=sha256:481caa481374e813c1b176ada14e97f1f67a4539ce9cfeb3f350d78d6370c2e8
typing-inspection==0.4.5 --hash=sha256:bc210535442b39e1bf2805e0c7a17dfd6a4ace760c84c7f7d16245d23a6b1c39
urllib3==2.8.0 --hash=sha256:0cf3cae568d36aa9576b28dfb35f11328f1cb974ca7647d9475ebb86c75ac6e3
WHEELS
    (
        cd "$temp_dir"
        export XDG_CACHE_HOME="$temp_dir/cache" XDG_DATA_HOME="$temp_dir/data"
        export PIP_CONFIG_FILE=/dev/null
        "$python" -I -m pip --isolated --disable-pip-version-check install --quiet --no-input \
            --no-cache-dir --only-binary=:all: --require-hashes --index-url https://pypi.org/simple \
            -r verifier-requirements.txt &&
        "$python" -I -m sigstore verify identity \
            --cert-identity 'https://github.com/strikebu77/noide/.github/workflows/macos.yml@refs/heads/main' \
            --cert-oidc-issuer 'https://token.actions.githubusercontent.com' \
            --bundle "$archive.sha256.sigstore.json" "$archive.sha256"
    ) || fail 'nightly signature verification failed.'

    manifest=$(cat "$temp_dir/$archive.sha256")
    digest=${manifest%% *}
    case "$digest" in *[!0-9a-f]*) fail 'checksum verification failed.' ;; esac
    { [ "${#digest}" -eq 64 ] && [ "$manifest" = "$digest  $archive" ] &&
        (cd "$temp_dir" && printf '%s  %s\n' "$digest" "$archive" | shasum -a 256 -c); } ||
        fail 'checksum verification failed; rerun the installer to retry.'
    tar -xzf "$temp_dir/$archive" -C "$temp_dir" noide
    [ -f "$temp_dir/noide" ] && [ ! -L "$temp_dir/noide" ] ||
        fail 'the archive does not contain a regular noide binary.'

    mkdir -p "$install_dir"
    staged_binary=$(mktemp "$install_dir/.noide.XXXXXX")
    install -m 755 "$temp_dir/noide" "$staged_binary"
    # Rename on the same filesystem: an interrupted update leaves the old binary intact.
    mv -f "$staged_binary" "$install_dir/noide"
    staged_binary=
    if [ ! -L "$install_dir/ni" ]; then
        ln -s noide "$install_dir/ni"
    fi

    printf 'Installed noide and ni to %s\n' "$install_dir"
    case ":${PATH:-}:" in
        *:"$install_dir":*) printf 'Run: ni (or noide)\n' ;;
        *)
            case "${SHELL:-/bin/zsh}" in
                */zsh|zsh)
                    configure_path "${ZDOTDIR:-$HOME}/.zshrc"
                    printf 'Open a new terminal, then run: ni (or noide)\n'
                    ;;
                */bash|bash)
                    configure_path "$HOME/.bashrc"
                    # Login Bash reads only the first existing file in this list.
                    if [ -f "$HOME/.bash_profile" ]; then
                        configure_path "$HOME/.bash_profile"
                    elif [ -f "$HOME/.bash_login" ]; then
                        configure_path "$HOME/.bash_login"
                    elif [ -f "$HOME/.profile" ]; then
                        configure_path "$HOME/.profile"
                    else
                        configure_path "$HOME/.bash_profile"
                    fi
                    printf 'Open a new terminal, then run: ni (or noide)\n'
                    ;;
                *) printf 'Add %s to your PATH, then run ni (or noide).\n' "$install_dir" ;;
            esac
            printf 'For this terminal, run: export PATH=%s:"$PATH"\n' "$quoted_dir"
            ;;
    esac
    printf 'Run this installer again to update.\n'
)

main "$@"
