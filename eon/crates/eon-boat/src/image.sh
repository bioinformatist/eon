# shellcheck shell=bash
# Pinned image marker on the guest: 0 verified, 94 absent or unreadable, 95 different.
# $1 is the expected recipe digest. Ownership and mode are read before content, so a
# marker the build user cannot read is still judged by its mode.
marker=/opt/eon-boat/recipe.sha256
if [ -L "$marker" ]; then exit 95; fi
[ -e "$marker" ] || exit 94
[ -f "$marker" ] || exit 95
read -r identity size < <(stat -c '%u:%g:%a %s' -- "$marker") || exit 94
[ "$identity" = 0:0:444 ] && [ "$size" = 65 ] || exit 95
printf '%s\n' "$1" | cmp -s - "$marker"
case $? in
  0) exit 0 ;;
  1) exit 95 ;;
  *) exit 94 ;;
esac
