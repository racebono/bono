"""Copy a recording and cut the copy at a moment of its latest epoch, as if recording had stopped
there.

    python scripts/cut_recording.py SOURCE DEST SESSION_TIME

SOURCE is only ever read: it is copied byte for byte (no SQLite connection is opened on it), and
the script fails if its size or modified time changed. It refuses a SOURCE with a -wal, -shm or
-journal file beside it (a byte copy could then be inconsistent), a DEST that exists, and a DEST in
SOURCE's directory (where it could pass for one of SOURCE's own files). On any failure DEST is
removed, so a full, uncut copy is never left behind.

SESSION_TIME must fall within the latest epoch's session rows; the script prints that epoch's
session type and time range.

In DEST only it deletes every row of the latest epoch with session_time > SESSION_TIME, with their per-wheel, per-sector, car-state
and setup rows. Forecast generations newer than the newest written by SESSION_TIME are deleted too.
"""

import os
import shutil
import sqlite3
import sys


def stamp(path):
    s = os.stat(path)
    return s.st_size, s.st_mtime_ns


def cut(conn, t):
    epoch, telemetry_from, session_from, standings_from = conn.execute(
        "SELECT id, telemetry_from, session_from, standings_from FROM epoch ORDER BY id DESC LIMIT 1"
    ).fetchone()
    kind, first, last = conn.execute(
        "SELECT MAX(session_type), MIN(session_time), MAX(session_time) FROM session WHERE id >= ?",
        (session_from,),
    ).fetchone()
    print(f"cutting epoch {epoch} ({kind}, {first} to {last} s) at session time {t}")
    if first is None or not first <= t <= last:
        raise SystemExit("SESSION_TIME isn't within the latest epoch")
    conn.execute("DELETE FROM telemetry WHERE id >= ? AND session_time > ?", (telemetry_from, t))
    conn.execute("DELETE FROM session WHERE id >= ? AND session_time > ?", (session_from, t))
    conn.execute("DELETE FROM standings WHERE id >= ? AND session_time > ?", (standings_from, t))
    conn.execute(
        "DELETE FROM telemetry_wheel WHERE telemetry_id > (SELECT COALESCE(MAX(id), 0) FROM telemetry)"
    )
    conn.execute(
        "DELETE FROM car_state WHERE telemetry_id > (SELECT COALESCE(MAX(id), 0) FROM telemetry) "
        "OR (telemetry_id >= ? AND session_time > ?)",
        (telemetry_from, t),
    )
    conn.execute(
        "DELETE FROM session_sector WHERE session_id > (SELECT COALESCE(MAX(id), 0) FROM session)"
    )
    conn.execute(
        "DELETE FROM standing_sector WHERE standing_id > (SELECT COALESCE(MAX(id), 0) FROM standings)"
    )
    conn.execute(
        "DELETE FROM setup_set WHERE telemetry_id > (SELECT COALESCE(MAX(id), 0) FROM telemetry)"
    )
    conn.execute("DELETE FROM setup WHERE setup_set_id NOT IN (SELECT id FROM setup_set)")
    # Forecast rows carry the session time they were read at, not an epoch: keep every
    # generation up to the newest read by the cut
    kept = conn.execute(
        "SELECT MAX(generation) FROM forecast WHERE session_time <= ?", (t,)
    ).fetchone()[0]
    if kept is not None:
        conn.execute("DELETE FROM forecast WHERE generation > ?", (kept,))
    later = conn.execute(
        "SELECT COUNT(*) FROM telemetry WHERE id >= ? AND session_time > ?", (telemetry_from, t)
    ).fetchone()[0]
    assert later == 0


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    source, dest, t = sys.argv[1], sys.argv[2], float(sys.argv[3])
    if os.path.exists(dest):
        sys.exit(f"{dest} exists")
    same_dir = os.path.normcase(os.path.dirname(os.path.abspath(dest))) == os.path.normcase(
        os.path.dirname(os.path.abspath(source))
    )
    if same_dir:
        sys.exit("DEST must be in another directory than SOURCE")
    for suffix in ("-wal", "-shm", "-journal"):
        if os.path.exists(source + suffix):
            sys.exit(f"{source}{suffix} exists: the recording may be open")

    before = stamp(source)
    os.makedirs(os.path.dirname(os.path.abspath(dest)), exist_ok=True)
    try:
        shutil.copyfile(source, dest)
        if stamp(source) != before:
            raise SystemExit("SOURCE changed while it was copied")
        conn = sqlite3.connect(dest)
        try:
            with conn:
                cut(conn, t)
            for table in ("epoch", "telemetry", "car_state", "session", "standings", "forecast", "setup_set"):
                print(f"{table}: {conn.execute(f'SELECT COUNT(*) FROM {table}').fetchone()[0]} rows kept")
        finally:
            conn.close()
    except BaseException:
        if os.path.exists(dest):
            os.remove(dest)
        raise

    if stamp(source) != before:
        sys.exit("SOURCE changed")
    print("source unchanged")


if __name__ == "__main__":
    main()
