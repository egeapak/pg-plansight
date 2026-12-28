#!/usr/bin/env bash
# Shared by the in-container package tests: distro detection, PostgreSQL
# provisioning from PGDG, and the pass/fail helpers. Sourced, not run.
set -uo pipefail
PG="${PG:?}"
. /etc/os-release
case "$ID" in
    ubuntu | debian) FAMILY=deb ;;
    *) FAMILY=rpm ;;
esac

if [ "$FAMILY" = deb ]; then
    PGBIN="/usr/lib/postgresql/$PG/bin"
    LIBDIR="/usr/lib/postgresql/$PG/lib"
    EXTDIR="/usr/share/postgresql/$PG/extension"
else
    PGBIN="/usr/pgsql-$PG/bin"
    LIBDIR="/usr/pgsql-$PG/lib"
    EXTDIR="/usr/pgsql-$PG/share/extension"
fi
PGDATA=/var/lib/pgtest/data
PGLOGDIR=/var/log/pgtest
PGLOG=$PGLOGDIR/pg.log
WORKLOAD=7

failures=0
pass() { printf '  ok   %s\n' "$1"; }
fail() { printf '  FAIL %s\n' "$1"; failures=$((failures + 1)); }
check() { # check <description> <command...>; prints the output tail on failure
    local what="$1" out
    shift
    if out="$("$@" 2>&1)"; then pass "$what"; else fail "$what"; printf '%s\n' "$out" | tail -8 | sed 's/^/         | /'; fi
}
step() { printf '\n== %s\n' "$1"; }
sql() { su postgres -c "$PGBIN/psql -v ON_ERROR_STOP=1 -X -At -d postgres -c \"$1\""; }

# ---------------------------------------------------------------- provision
step "provision ($ID $VERSION_ID, PG$PG, $FAMILY)"
if [ "$FAMILY" = deb ]; then
    export DEBIAN_FRONTEND=noninteractive
    case "${VERSION_CODENAME:-}" in
        stretch | buster)
            # Debian 9/10 are EOL; their mirrors moved to archive.debian.org.
            sed -i "s|deb.debian.org|archive.debian.org|; s|security.debian.org|archive.debian.org|; /$VERSION_CODENAME-updates/d" /etc/apt/sources.list
            echo 'Acquire::Check-Valid-Until "false";' > /etc/apt/apt.conf.d/99archive
            ;;
    esac
    apt-get update -qq
    # apt before 1.5 (xenial, stretch) needs apt-transport-https for the PGDG repo.
    apt-get install -y -qq --no-install-recommends curl ca-certificates gnupg locales python3 apt-transport-https >/dev/null
    curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc | apt-key add - >/dev/null 2>&1 \
        || { curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc | gpg --dearmor -o /etc/apt/trusted.gpg.d/pgdg.gpg; }
    codename="${VERSION_CODENAME:-$(. /etc/os-release; echo "$UBUNTU_CODENAME")}"
    case "$codename" in
        xenial | bionic | stretch | buster) repo="https://apt-archive.postgresql.org/pub/repos/apt" ;; # past PGDG main support
        *) repo="https://apt.postgresql.org/pub/repos/apt" ;;
    esac
    echo "deb $repo $codename-pgdg main" > /etc/apt/sources.list.d/pgdg.list
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends "postgresql-$PG" >/dev/null
else
    major="${VERSION_ID%%.*}"
    arch="$(uname -m)"
    if [ "$major" = 7 ]; then
        # CentOS 7 (glibc 2.17) is EOL: its repos moved to vault.centos.org (aarch64
        # under altarch/), and PGDG keeps its EL7 builds (PG 12-15) only in the
        # archive, as bare rpms without repodata.
        sed -i -e 's/^mirrorlist/#mirrorlist/' \
            -e 's|^#baseurl=http://mirror.centos.org/centos/$releasever|baseurl=http://vault.centos.org/7.9.2009|' \
            -e 's|^#baseurl=http://mirror.centos.org/altarch/$releasever|baseurl=http://vault.centos.org/altarch/7.9.2009|' \
            /etc/yum.repos.d/CentOS-*.repo
        # PGDG's EL7 servers (PG15) need libzstd, which only EPEL has; EPEL 7
        # survives in the Fedora archive.
        printf '[epel-archive]\nname=EPEL 7 archive\nbaseurl=https://archives.fedoraproject.org/pub/archive/epel/7/%s/\ngpgcheck=0\n' "$arch" \
            > /etc/yum.repos.d/epel-archive.repo
        yum -q -y install python3 curl >/dev/null
        base="https://yum-archive.postgresql.org/$PG/redhat/rhel-7-$arch"
        ver="$(curl -fsSL "$base/" | grep -o "postgresql$PG-server-[0-9][^\"]*\.rpm" | sort -V | tail -1 | sed "s/postgresql$PG-server-//; s/\.rpm//")"
        yum -q -y install $(for n in "" -libs -server -contrib; do printf '%s ' "$base/postgresql$PG$n-$ver.rpm"; done) >/dev/null
    else
        # Images ship curl-minimal; asking for curl can conflict with it.
        dnf -qy install python3 $(command -v curl >/dev/null || echo curl) >/dev/null
        dnf -qy install "https://download.postgresql.org/pub/repos/yum/reporpms/EL-$major-$arch/pgdg-redhat-repo-latest.noarch.rpm" >/dev/null
        dnf -qy module disable postgresql >/dev/null 2>&1 || true
        if ! dnf -qy install "postgresql$PG-server" "postgresql$PG-contrib" >/dev/null; then
            # PGDG's live yum repo drops EOL majors (PG12, and PG14 in December 2026).
            # The archive keeps them, under rhel-8 for PG12 and rhel-9.9 for PG14.
            echo "   PostgreSQL $PG is not in the live repo, trying the archive"
            for release in "$major" "$VERSION_ID"; do
                base="https://yum-archive.postgresql.org/$PG/redhat/rhel-$release-$arch"
                ver="$(curl -fsSL "$base/" | grep -o "postgresql$PG-server-[0-9][^\"]*\.rpm" | sort -V | tail -1 | sed "s/postgresql$PG-server-//; s/\.rpm//")"
                [ -n "$ver" ] && break
            done
            dnf -qy install $(for n in "" -libs -server -contrib; do printf '%s ' "$base/postgresql$PG$n-$ver.rpm"; done) >/dev/null
        fi
    fi
fi
# EL7 has yum only.
dnf_or_yum() { if command -v dnf >/dev/null; then dnf "$@"; else yum "$@"; fi; }
ls "$PGBIN/postgres" >/dev/null || { echo "no server binary at $PGBIN"; exit 2; }


start_cluster() { # start_cluster <preload-libraries>
    mkdir -p "$PGLOGDIR" /var/lib/pgtest
    chown postgres "$PGLOGDIR" /var/lib/pgtest
    [ -d "$PGDATA" ] || su postgres -c "$PGBIN/initdb -D $PGDATA -A trust >/dev/null"
    sed -i '/^# pkgtest begin/,/^# pkgtest end/d' "$PGDATA/postgresql.conf"
    cat >> "$PGDATA/postgresql.conf" <<CONF
# pkgtest begin
shared_preload_libraries = '$1'
logging_collector = on
log_directory = '$PGLOGDIR'
log_filename = 'pg.log'
log_line_prefix = '%m [%p] %q%u@%d '
auto_explain.log_min_duration = 0
auto_explain.log_analyze = on
auto_explain.log_format = 'text'
plansight.capture_mode = 'hook'
plansight.sample_rate = 1.0
plansight.min_duration_ms = 0
plansight.flush_interval = 1
port = 5432
unix_socket_directories = '/tmp'
# pkgtest end
CONF
    su postgres -c "$PGBIN/pg_ctl -D $PGDATA -l $PGLOGDIR/ctl.log -w start" >/dev/null
}
# plansight_check() must answer, return at least one row, and none of them an error.
plansight_check_ok() {
    local out
    out="$(su postgres -c "$PGBIN/psql -v ON_ERROR_STOP=1 -X -At -d postgres -c \"SELECT severity FROM plansight_check()\"")" || return 1
    [ -n "$out" ] && ! grep -qx error <<<"$out"
}
stop_cluster() { su postgres -c "$PGBIN/pg_ctl -D $PGDATA -m fast -w stop" >/dev/null; }
export PGHOST=/tmp
