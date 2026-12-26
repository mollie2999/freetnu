# list.sh DIR: what is there, one line each
cd $1 || exit 1
find . ! -name MANIFEST | sort | while read -r f; do
  if [ -L "$f" ]; then echo "$(stat -c '%f %u %g %h' "$f") $f -> $(readlink "$f" | md5sum | cut -c1-32)"
  elif [ -f "$f" ]; then echo "$(stat -c '%f %u %g %h %s %Y' "$f") $f $(sha256sum < "$f" | cut -c1-32)"
  elif [ -d "$f" ]; then echo "$(stat -c '%f %u %g' "$f") $f $(ls -a "$f" | wc -l)"
  else echo "$(stat -c '%f %u %g %h %t %T' "$f") $f"; fi
done
