#!/bin/sh
# Offline installer tests. Needs the installer prerequisites and zip.
set -eu
unset CDPATH ZIP ZIPOPT version
# Multicall coreutils dispatches by basename, so keep the original ln path.
real_ln=$(command -v ln || :)
case "$real_ln" in
    /ln|/*/ln) ;;
    *) printf 'Expected an absolute path ending in /ln, got %s\n' "${real_ln:-no ln on PATH}" >&2; exit 1 ;;
esac
installer=$(cd "$(dirname "$0")/../.." && pwd)/site/install.sh
work=$(mktemp -d "${TMPDIR:-/tmp}/wing-test.XXXXXXXX")
cleanup() {
    if [ "$?" -ne 0 ] && [ -f "$work/output" ]; then cat "$work/output"; fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP
cd "$work"
mkdir tools fixtures home
for tool in sh perl unzip sed mktemp mkdir rm chmod cp; do
    ln -s "$(command -v "$tool")" "tools/$tool"
done
cat > tools/ln <<'STUB'
#!/bin/sh
set -eu
: "${REAL_LN:?Installer fixture must pass the host ln path}"
if [ "$CASE" = collision ] && [ "${1##*/}" = wing ]; then
    printf 'concurrent' > "$WING_HOME/bin/wing"
fi
exec "$REAL_LN" "$@"
STUB
cat > tools/uname <<'STUB'
#!/bin/sh
case "$CASE:$1" in
    mac*:-s) echo Darwin ;;
    mac*:-m|arm:-m) echo arm64 ;;
    *:-s) echo Linux ;;
    *:-m) echo x86_64 ;;
esac
STUB
cat > tools/getconf <<'STUB'
#!/bin/sh
case "$CASE" in
    musl) exit 1 ;;
    old) echo 'glibc 2.27' ;;
    *) echo 'glibc 2.28' ;;
esac
STUB
cat > tools/sw_vers <<'STUB'
#!/bin/sh
if [ "$CASE" = macold ]; then echo 12.7; else echo 13.0; fi
STUB
cat > tools/curl <<'STUB'
#!/bin/sh
set -eu
while [ "$1" != -o ]; do shift; done
out=$2
url=$3
printf '%s\n' "$url" >> "$HOME/requests"
case "$url" in
    https://api.github.com/repos/lpdink/wing-agent/releases/latest|https://api.github.com/repos/lpdink/wing-agent/releases/tags/v0.12.0)
        json=fixtures/release.json
        [ ! -f "fixtures/$CASE.json" ] || json=fixtures/$CASE.json
        cp "$json" "$out" ;;
    https://github.com/lpdink/wing-agent/releases/download/v0.12.0/*.whl)
        case "$CASE:${url##*/}" in
            download:wing_gateway*) exit 22 ;;
            mirror:wing_gateway*) exit 28 ;;
            mirrorbad:wing_gateway*) exit 35 ;;
        esac
        cp "fixtures/${url##*/}" "$out"
        case "$CASE:${url##*/}" in
            tamper:wing_gateway*) printf 'corrupt' >> "$out" ;;
            broken:wing_gateway*) cp fixtures/wrong.zip "$out" ;;
        esac ;;
    https://pypi.org/pypi/wing-gateway/0.12.0/json) cp "fixtures/$CASE.pypi" "$out" ;;
    https://files.pythonhosted.org/packages/ab/cd/wing_gateway*.whl) cp "fixtures/${url##*/}" "$out" ;;
    *) exit 90 ;;
esac
STUB
chmod +x tools/ln tools/uname tools/getconf tools/sw_vers tools/curl

cd fixtures
wheel() {
    member=$1-0.12.0.data/scripts/$2
    mkdir -p "${member%/*}"
    printf '#!/bin/sh\necho %s\n' "$2" > "$member"
    for target in manylinux_2_28_x86_64 "macosx_${3}_0_arm64"; do
        zip -q "$1-0.12.0-py3-none-$target.whl" "$member"
    done
}
wheel wing_cli wing 11
wheel wing_gateway wing-gateway 13
zip -q wrong.zip wing_cli-0.12.0.data/scripts/wing
perl -MJSON::PP -MDigest::SHA -e '
    my @assets = map { +{ name => $_, digest => "sha256:" . Digest::SHA->new(256)->addfile($_)->hexdigest } } @ARGV;
    my $release = { tag_name => "v0.12.0", prerelease => JSON::PP::false, draft => JSON::PP::false, assets => \@assets };
    print encode_json($release);
    my ($gateway) = grep { $_->{name} =~ /^wing_gateway.*manylinux/ } @assets;
    my $name = $gateway->{name};
    open my $mirror, ">", "mirror.pypi" or die $!;
    print $mirror encode_json({urls => [{ filename => $name, digests => { sha256 => substr($gateway->{digest}, 7) },
        url => "https://files.pythonhosted.org/packages/ab/cd/$name" }]});
    open my $broken, ">", "broken.json" or die $!;
    $gateway->{digest} = "sha256:" . Digest::SHA->new(256)->addfile("wrong.zip")->hexdigest;
    print $broken encode_json($release);
' wing_*.whl > release.json
sed 's/"prerelease":false/"prerelease":true/' release.json > preview.json
sed 's/"draft":false/"draft":true/' release.json > draft.json
sed 's/v0.12.0/readme-assets/' release.json > assets.json
sed 's/wing_gateway-0.12.0/wing_gateway-0.11.0/g' release.json > mixed.json
sed 's/sha256:/unknown:/g' release.json > digest.json
sed 's/macosx_13_0_arm64/manylinux_2_28_x86_64/g' release.json > duplicate.json
sed 's/wing_gateway/other/g' release.json > missing.json
sed 's/macosx_13_0/macosx_14_0/' release.json > macnew.json
sed 's/sha256/other/g' mirror.pypi > mirrorbad.pypi
cd ..

root="$work/home/wing's [test]"
invoke_installer() {
    interpreter=$1
    shift
    cat "$installer" | env -i PATH="$work/tools" REAL_LN="$real_ln" CASE="$case_name" HOME="$work/home" WING_HOME="$root" \
        WING_SESSIONS_PATH="$work/sessions" "$@" "$interpreter" -s -- ${version+"$version"}
}
run_install() {
    invoke_installer "$work/tools/sh" "$@" > output 2>&1
}
reject_early() {
    case_name=$1
    for shell in sh bash; do
        command -v "$shell" >/dev/null || continue
        status=0
        invoke_installer "$(command -v "$shell")" ${3+"$3"} > stdout 2> output || status=$?
        # A premature EXIT trap can add a nounset diagnostic even when the shell preserves exit 1.
        if [ "$status" -ne 1 ] || [ -s stdout ] || [ "$(wc -l < output)" -ne 1 ] ||
            ! grep -Fq "Wing install failed: $2" output || [ -e home/requests ]; then
            printf 'Unexpected rejection for %s under %s (exit %s)\n' "$case_name" "$shell" "$status" >&2
            cat stdout >&2
            exit 1
        fi
        printf 'ok - rejected %s before download (%s)\n' "$case_name" "$shell"
    done
}
reject() {
    case_name=$1
    if run_install ${3+"$3"}; then echo "Unexpected success for $1"; exit 1; fi
    grep -Fq "$2" output
    printf 'ok - rejected %s\n' "$case_name"
}
clean() {
    [ ! -d "$root/bin" ] || [ -z "$(ls -A "$root/bin")" ]
}
reject_early arm 'Unsupported Linux arm64'
reject_early musl 'Linux requires glibc 2.28+'
reject_early old 'Linux requires glibc 2.28+'
reject_early macold 'macOS 13+ required'
reject_early override 'WING_GATEWAY_CMD is set' WING_GATEWAY_CMD=
reject_early relative 'Set WING_HOME to an absolute path' WING_HOME=relative
version=readme-assets
reject_early pin 'Expected a version'
unset version
printf '#!/bin/sh\nexit 1\n' > tools/wing
chmod +x tools/wing
reject_early existing "Found $work/tools/wing on PATH"
rm tools/wing
mkdir -p "$root/core" sessions
ln -s core "$root/bin"
reject_early linked_bin "Refusing to install through a symlink at $root/bin"
rm "$root/bin"
mkdir "$root/bin"
printf 'keep' > "$root/core/config.yaml"
printf 'original' > "$root/bin/wing-gateway"
reject_early gateway "Already exists: $root/bin/wing-gateway"
[ "$(cat "$root/bin/wing-gateway")" = original ]
rm "$root/bin/wing-gateway"
ln -s missing "$root/bin/wing"
reject_early symlink "Already exists: $root/bin/wing"
[ -L "$root/bin/wing" ]
rm "$root/bin/wing"
for bad in preview draft assets mixed digest duplicate missing; do
    reject "$bad" 'Invalid GitHub release metadata'
    clean
done
reject macnew 'needs macOS 14'
clean
reject download 'Could not download'
clean
grep -Fq 'wing_gateway-0.12.0-' output
reject tamper 'SHA-256 mismatch'
clean
reject broken 'Cannot extract wing-gateway'
clean
reject mirrorbad 'No matching PyPI wheel'
clean
reject collision "Cannot link wing in $root/bin"
[ "$(cat "$root/bin/wing")" = concurrent ]
rm "$root/bin/wing"
clean
case_name=mirror
run_install WING_HOME='~/through-mirror'
grep -Fq 'Trying the same wheel on PyPI' output
[ -x home/through-mirror/bin/wing-gateway ]
printf 'ok - download timeout and verified mirror\n'
case_name=linux
run_install
grep -Fq 'Installed Wing 0.12.0' output
[ "$("$root/bin/wing" --version)" = wing ]
[ "$("$root/bin/wing-gateway")" = wing-gateway ]
[ "$(cat "$root/core/config.yaml")" = keep ]
[ -z "$(ls -A sessions)" ]
[ "$(ls -A "$root/bin")" = "$(printf 'wing\nwing-gateway')" ]
sed -n '/^  export PATH=/p' output > path.sh
printf 'command -v wing\n' >> path.sh
[ "$(env -i PATH=/usr/bin:/bin sh path.sh)" = "$root/bin/wing" ]
rm home/requests
reject_early reinstall "Already exists: $root/bin/wing"
[ "$("$root/bin/wing")" = wing ]
printf 'ok - Linux latest, quoted PATH and preserved YAML\n'
case_name=mac
version=0.12.0
run_install WING_HOME=
grep -Fq 'releases/tags/v0.12.0' home/requests
grep -Fq 'macosx_11_0_arm64' output
grep -Fq 'macosx_13_0_arm64' output
[ -x home/.wing/bin/wing ]
[ -x home/.wing/bin/wing-gateway ]
printf 'ok - macOS metadata, pinned release and default home\n'
