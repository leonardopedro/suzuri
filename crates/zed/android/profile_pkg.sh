#!/system/bin/sh
# The profile's `pkg`: the command a Termux user already knows, aimed at the
# profile's own package engine instead of the prefix's apt wrapper.
#
# TermuxBootstrap writes this file into <prefix>/profile/bin, and the app puts
# that directory first on PATH once a profile exists, so `pkg` means "this
# profile's packages"; the Termux prefix's `pkg` is only reached while no
# profile has been installed.
#
# A package is fetched from a signed channel, never from a bare URL: the
# channel's public key is what lets avm-pkg refuse a substituted manifest, so
# a command that fetches nothing is better than one that fetches unverified
# bytes.

set -u

# `avm-pkg` sits in the Termux prefix's bin, which the app keeps on PATH.
if ! command -v avm-pkg >/dev/null 2>&1; then
    echo "pkg: avm-pkg is not on PATH, so this profile cannot manage packages." >&2
    echo "pkg: reinstall the app; a build whose assets lack the engine has no package manager." >&2
    exit 127
fi

channel_url=${AVM_CHANNEL_URL:-}
channel_signer=${AVM_CHANNEL_SIGNER:-}

# The app writes the channel it hydrated from into the files directory, so a
# shell installs from the same channel the app verified. Values already in the
# environment win, so a caller can point one command at another channel.
channel_config=${AVM_PREFIX:-}/etc/avm/channel
if [ -z "$channel_url" ] && [ -r "$channel_config" ]; then
    while IFS='=' read -r name value; do
        case $name in
            AVM_CHANNEL_URL) channel_url=${channel_url:-$value} ;;
            AVM_CHANNEL_SIGNER) channel_signer=${channel_signer:-$value} ;;
        esac
    done <"$channel_config"
fi

usage() {
    cat <<'EOF'
pkg install <name> [avm-pkg flags]   install a package from the channel
pkg upgrade <name> [avm-pkg flags]   replace an installed package with the channel's
pkg remove <name>                    drop a package from this profile
pkg help                             show this text
EOF
}

# Both halves decide what may be installed: the URL says where the bytes come
# from, the key says whose manifests are accepted.
require_channel() {
    if [ -n "$channel_url" ] && [ -n "$channel_signer" ]; then
        return 0
    fi
    echo "pkg: no package channel is set for this build, so nothing can be fetched." >&2
    echo "pkg: set AVM_CHANNEL_URL to the channel's R2 base URL and AVM_CHANNEL_SIGNER to" >&2
    echo "pkg: the channel's public key, then run \`pkg install <name>\` again:" >&2
    echo "pkg:   export AVM_CHANNEL_URL=https://<the bucket's static HTTPS host>/<channel>" >&2
    echo "pkg:   export AVM_CHANNEL_SIGNER=<the channel's public key>" >&2
    echo "pkg: a build with no channel still runs what the profile already holds." >&2
    return 1
}

command_name=${1:-}
if [ $# -gt 0 ]; then
    shift
fi

case $command_name in
    install | upgrade)
        if [ $# -lt 1 ]; then
            echo "pkg: '$command_name' needs a package name." >&2
            exit 2
        fi
        require_channel || exit 1
        package_name=$1
        shift
        exec avm-pkg "$command_name" "$package_name" \
            --remote "$channel_url" \
            --allow-signer "$channel_signer" \
            "$@"
        ;;
    remove)
        if [ $# -lt 1 ]; then
            echo "pkg: 'remove' needs a package name." >&2
            exit 2
        fi
        exec avm-pkg remove "$@"
        ;;
    help | --help | -h)
        usage
        ;;
    "")
        usage >&2
        exit 2
        ;;
    *)
        # This `pkg` serves the profile only; forwarding an apt verb would mix
        # two package managers into one prefix.
        echo "pkg: '$command_name' is not a profile command." >&2
        echo "pkg: this profile installs packages with a signed channel; run 'pkg help'." >&2
        exit 2
        ;;
esac
