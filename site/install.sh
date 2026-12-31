#!/bin/sh
# Install the native commands from one published Wing release.
set -eu
umask 077
export LC_ALL=C
unset CDPATH UNZIP UNZIPOPT PERL5OPT PERL5LIB PERLLIB

fail() {
    printf 'Wing install failed: %s\n' "$*" >&2
    exit 1
}

platform() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os/$arch" in
        Linux/x86_64)
            libc=$(getconf GNU_LIBC_VERSION 2>/dev/null || :)
            case "$libc" in
                'glibc 2.'*) [ "${libc#glibc 2.}" -ge 28 ] || fail 'Linux requires glibc 2.28+' ;;
                *) fail 'Linux requires glibc 2.28+ (check getconf GNU_LIBC_VERSION)' ;;
            esac ;;
        Darwin/arm64)
            mac=$(sw_vers -productVersion)
            mac=${mac%%.*}
            [ "$mac" -ge 13 ] || fail 'macOS 13+ required' ;;
        *) fail "Unsupported $os $arch. Use Linux x86_64 (glibc 2.28+) or macOS arm64 (13+)." ;;
    esac
}

check_destination() {
    [ ! -L "$bin" ] || fail "Refusing to install through a symlink at $bin"
    for cmd in wing wing-gateway; do
        if [ -e "$bin/$cmd" ] || [ -L "$bin/$cmd" ]; then
            fail "Already exists: $bin/$cmd. $upgrade"
        fi
        if found=$(command -v "$cmd"); then
            fail "Found $found on PATH. $upgrade"
        fi
    done
    [ -z "${WING_GATEWAY_CMD+x}" ] || fail "WING_GATEWAY_CMD is set. $upgrade"
}

download() {
    dest=$2
    source_url=$1
    shift 2
    curl -qfsSL --proto '=https' --proto-redir '=https' --connect-timeout 15 \
        --max-time 600 --speed-time 15 "$@" -o "$dest" "$source_url"
}

# Emit only constrained filenames and hashes. Never use URLs from the response.
manifest() {
    perl -MJSON::PP -e '
        use strict;
        my ($os, $pin, $mac) = @ARGV;
        my $r = decode_json(do { local $/; <STDIN> });
        for (qw(draft prerelease)) {
            die "Expected a published stable release\n" unless JSON::PP::is_bool($r->{$_}) && !$r->{$_};
        }
        my ($v) = $r->{tag_name} =~ /\Av([0-9]+\.[0-9]+\.[0-9]+)\z/;
        die "Unexpected release tag\n" unless $v && (!$pin || $pin eq $v);
        my $target = $os eq "Linux" ? qr/manylinux_2_28_x86_64/ : qr/macosx_[0-9]+_0_arm64/;
        print "$v\n";
        for my $pkg (qw(wing_cli wing_gateway)) {
            my @matches = grep { $_->{name} =~ /\A$pkg-\Q$v\E-py3-none-$target\.whl\z/ } @{$r->{assets}};
            die "Expected one $pkg wheel for $os in v$v\n" unless @matches == 1;
            my $a = $matches[0];
            if ($a->{name} =~ /macosx_([0-9]+)_/) {
                die "$pkg needs macOS $1 or later\n" if $1 > $mac;
            }
            my ($hash) = $a->{digest} =~ /\Asha256:([0-9a-f]{64})\z/;
            die "Missing SHA-256 for $pkg\n" unless $hash;
            print "$a->{name} $hash\n";
        }
    ' "$os" "$pin" "${mac-}" < "$stage/release.json" > "$stage/manifest" || fail 'Invalid GitHub release metadata'
    {
        read -r version
        read -r cli cli_hash
        read -r gateway gateway_hash
    } < "$stage/manifest"
}

fetch_wheel() {
    printf 'Downloading %s\n' "$1"
    url=https://github.com/lpdink/wing-agent/releases/download/v$version/$1
    download "$url" "$stage/$1" --speed-limit 65536 || {
        case $? in
            6|7|18|28|35|52|55|56|92) ;; # Connection failures, incomplete transfers and timeouts.
            *) fail "Could not download $url" ;;
        esac
        # The release job publishes the same wheels on PyPI first. Keep GitHub as the trust source.
        printf 'GitHub transfer interrupted. Trying the same wheel on PyPI.\n' >&2
        download "https://pypi.org/pypi/$3/$version/json" "$stage/pypi.json" --speed-limit 1 --retry 2 || fail 'Cannot read PyPI metadata'
        mirror=$(perl -MJSON::PP -e '
            my ($file, $hash) = @ARGV;
            my $p = decode_json(do { local $/; <STDIN> });
            my @urls = grep { $_->{filename} eq $file && $_->{digests}{sha256} eq $hash } @{$p->{urls}};
            die unless @urls == 1 && $urls[0]{url} =~ m{\Ahttps://files\.pythonhosted\.org/packages/[a-f0-9/]+/\Q$file\E\z};
            print $urls[0]{url};
        ' "$1" "$2" < "$stage/pypi.json") || fail "No matching PyPI wheel for $1"
        download "$mirror" "$stage/$1" --speed-limit 1 --retry 2 || fail "Could not download $mirror"
    }
    perl -MDigest::SHA -e 'exit(Digest::SHA->new(256)->addfile(*STDIN)->hexdigest ne $ARGV[0])' \
        "$2" < "$stage/$1" || fail "SHA-256 mismatch for $1"
}

extract() {
    # Info-ZIP interprets wildcards even in a quoted archive path.
    (cd -P "$stage" && unzip -p "$1" "$2-$version.data/scripts/$3" > "$3") || fail "Cannot extract $3"
    [ -s "$stage/$3" ] || fail "Empty executable: $3"
    chmod 755 "$stage/$3"
}

cleanup() {
    # Undo only our own gateway link if publication of the CLI failed.
    if [ "$stage/wing-gateway" -ef "$bin/wing-gateway" ] && ! [ "$stage/wing" -ef "$bin/wing" ]; then
        rm -f "$bin/wing-gateway"
    fi
    rm -rf "$stage"
}

main() {
    [ "$#" -le 1 ] || fail 'Usage: sh install.sh [X.Y.Z]'
    for tool in curl unzip perl; do
        command -v "$tool" >/dev/null || fail "Install $tool and try again"
    done
    perl -MJSON::PP -MDigest::SHA -e 1 || fail 'Install Perl with JSON::PP and Digest::SHA'
    platform
    pin=${1-}
    endpoint=latest
    if [ "$#" -eq 1 ]; then
        perl -e 'exit($ARGV[0] !~ /\A[0-9]+\.[0-9]+\.[0-9]+\z/)' -- "$pin" || fail 'Expected a version like 0.11.0'
        endpoint=tags/v$pin
    fi
    root=${WING_HOME:-${HOME:?Set HOME or WING_HOME}/.wing}
    case "$root" in
        '~') root=${HOME:?Set HOME} ;;
        '~/'*) root=${HOME:?Set HOME}/${root#\~/} ;;
    esac
    case "$root" in
        *:*|*[[:cntrl:]]*) fail 'WING_HOME cannot contain a colon or control characters' ;;
        /*) bin=${root%/}/bin ;;
        *) fail 'Set WING_HOME to an absolute path' ;;
    esac
    upgrade='For upgrades, stop the old gateway and make a cold backup first. See https://github.com/lpdink/wing-agent/blob/develop/docs/install.md'
    check_destination
    if [ -d "$root/core" ] || [ -n "${WING_SESSIONS_PATH:-}" ]; then
        printf 'Existing Wing data or external sessions may be in use. %s\n' "$upgrade" >&2
    fi
    mkdir -p "$bin"
    stage=$(mktemp -d "$bin/.wing-install.XXXXXXXX")
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    download "https://api.github.com/repos/lpdink/wing-agent/releases/$endpoint" "$stage/release.json" --speed-limit 1 --retry 2 ||
        fail 'Cannot fetch release metadata. Check the version, network and GitHub API rate limit.'
    manifest
    fetch_wheel "$cli" "$cli_hash" wing-cli
    fetch_wheel "$gateway" "$gateway_hash" wing-gateway
    extract "$cli" wing_cli wing
    extract "$gateway" wing_gateway wing-gateway
    check_destination
    # Hard links publish complete files without clobbering a concurrent install.
    ln "$stage/wing-gateway" "$bin/" || fail "Cannot link wing-gateway in $bin"
    ln "$stage/wing" "$bin/" || fail "Cannot link wing in $bin"
    printf 'Installed Wing %s (verified SHA-256)\n  %s/wing\n  %s/wing-gateway\n' "$version" "$bin" "$bin"
    printf 'In your shell, add this directory to PATH and verify the CLI:\n'
    quoted=$(printf '%s' "$bin" | sed "s/'/'\\\\''/g")
    printf "  export PATH='%s':\"\$PATH\"\n  wing --version\n" "$quoted"
    printf 'No gateway was started. Keep the same WING_HOME when running Wing.\n'
}

# Keep execution last so a truncated pipe cannot start an installation.
main "$@"
