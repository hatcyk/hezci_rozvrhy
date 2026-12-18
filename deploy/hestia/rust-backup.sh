#!/bin/bash
# Backup of the SQLite database of the Rust server, safe while the server runs.
#
#   deploy/hestia/rust-backup.sh
#
# Writes ../backups/lepsi-rozvrh-<time>.db.gz (mode 0600) with SQLite's online backup,
# checks the copy (PRAGMA integrity_check) and keeps the newest BACKUP_KEEP files
# (default 14). The copy holds everything the server stores, push tokens included: keep
# copies only where the service account key may be kept too. Cron line (once a day):
#   20 3 * * * cd <private>/nodeapp && deploy/hestia/rust-backup.sh >> ../logs/rust-backup.log 2>&1
. "$(dirname "$0")/rust-lib.sh"

need python3 gzip
[ -f "$DB_FILE" ] || fail "no database at $DB_FILE"
mkdir -p "$BACKUP_DIR" && chmod 700 "$BACKUP_DIR"
target="$BACKUP_DIR/lepsi-rozvrh-$(timestamp).db"

python3 -I - "$DB_FILE" "$target" <<'PY'
import sqlite3, sys
source = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True, timeout=30)
copy = sqlite3.connect(sys.argv[2])
with copy:
    source.backup(copy)
check = copy.execute("PRAGMA integrity_check").fetchone()[0]
documents = copy.execute("SELECT count(*) FROM docs").fetchone()[0]
copy.close(); source.close()
if check != "ok":
    sys.exit(f"the copy is damaged: {check}")
print(f"{documents} documents")
PY
gzip -9 "$target"
chmod 600 "$target.gz"
printf '%s  %s  %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$target.gz" "$(du -h "$target.gz" | cut -f1)"

keep="${BACKUP_KEEP:-14}"
ls -1 "$BACKUP_DIR"/lepsi-rozvrh-*.db.gz 2>/dev/null | sort -r | tail -n +"$((keep + 1))" | while read -r old; do
    rm -f "$old"
done
