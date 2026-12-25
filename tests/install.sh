#!/bin/bash
# Runs the functions of wmde-session.install with stand-ins for systemctl and pacman, on a copy
# of nsswitch.conf: what the package changes, and what is left when it goes.
# Usage: tests/install.sh   (exit status 0 = every case passed)
set -u
FORK=$(cd "$(dirname "$0")/.." && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
failed=0

# The stand-ins keep the enabled units as files in $T/on; $T/asdeps names the packages that
# came in as dependencies.
systemctl() {
  local verb=$1
  shift
  [[ $1 == --now ]] && shift
  case $verb in
    is-enabled) [[ -e $T/on/$1 ]] ;;
    enable) touch "$T/on/$1" ;;
    disable) rm -f "$T/on/$1" ;;
    *) echo "unexpected: systemctl $verb $*" >&2; return 1 ;;
  esac
}
pacman() { grep -qxF "$2" "$T/asdeps"; }

# shellcheck disable=SC1090
. <(sed "s#/etc/nsswitch.conf#$T/nsswitch.conf#g; s#/var/lib/wmde#$T/lib/wmde#g" \
  "$FORK/wmde-session.install")

arch='hosts: mymachines resolve [!UNAVAIL=return] files myhostname dns'
ours='hosts: mymachines mdns_minimal [NOTFOUND=return] resolve [!UNAVAIL=return] files myhostname dns'
avahi=avahi-daemon.service
old=1.12.4.0-1
new=1.12.5.1-1

# fresh <hosts line> [unit already on]
fresh() {
  rm -rf "$T/on" "$T/lib"
  mkdir -p "$T/on"
  : >"$T/asdeps"
  printf 'passwd: files systemd\n%s\nnetworks: files\n' "$1" >"$T/nsswitch.conf"
  [[ -z ${2:-} ]] || touch "$T/on/$2"
}

# expect <case> <hosts line> <units on, space separated>
expect() {
  local hosts on
  hosts=$(grep hosts: "$T/nsswitch.conf")
  on=$(ls "$T/on" | tr '\n' ' ')
  if [[ $hosts == "$2" && ${on% } == "$3" ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1: [$hosts], on: ${on:-none}"
    failed=1
  fi
}

no_records() {
  [[ ! -e $T/lib/wmde ]] && return
  echo "FAIL $1: records left behind"
  failed=1
}

fresh "$arch"
post_install
expect "installed: module added, avahi on" "$ours" "$avahi"
pre_remove
expect "and removed: both undone" "$arch" ""
no_records "removed"

fresh "$arch" "$avahi"
post_install
pre_remove
expect "an avahi that was on before stays on" "$arch" "$avahi"

own='hosts: files mdns4_minimal [NOTFOUND=return] dns'
fresh "$own"
post_install
pre_remove
expect "the user's own mdns4 line is left alone" "$own" ""

own='hosts: files mdns_minimal [NOTFOUND=return] dns'
fresh "$own"
post_install
pre_remove
expect "so is one that reads like ours" "$own" ""

fresh "$arch"
post_install
sed -i 's/mdns_minimal \[NOTFOUND=return\] //' "$T/nsswitch.conf"
pre_remove
expect "the module taken out by hand in between" "$arch" ""

fresh "$ours" "$avahi"
echo nss-mdns >"$T/asdeps"
post_upgrade "$new" "$old"
pre_remove
expect "upgraded from a version without records: hosts restored, avahi stays" "$arch" "$avahi"

fresh "$ours" "$avahi"
post_upgrade "$new" "$old"
pre_remove
expect "the same with nss-mdns installed by the user: nothing changes" "$ours" "$avahi"

fresh "$arch"
echo nss-mdns >"$T/asdeps"
post_upgrade "$new" "$old"
expect "an upgrade does not bring back what was taken out" "$arch" ""

fresh "$arch"
echo nss-mdns >"$T/asdeps"
post_upgrade "$new" 1.12.0.3-1
expect "upgraded from before the module: added" "$ours" ""
pre_remove
expect "and removed again" "$arch" ""

fresh "$arch"
post_install
echo x >"$T/lib/wmde/wmde-desktop.units"
pre_remove
if [[ -f $T/lib/wmde/wmde-desktop.units ]]; then
  echo "ok   the record of another package stays"
else
  echo "FAIL the record of another package is gone"
  failed=1
fi

fresh "$arch"
rm "$T/nsswitch.conf"
post_install
pre_remove
if [[ ! -e $T/nsswitch.conf ]]; then
  echo "ok   no nsswitch.conf: none is made"
else
  echo "FAIL nsswitch.conf appeared"
  failed=1
fi

exit $failed
