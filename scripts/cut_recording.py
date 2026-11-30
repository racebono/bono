"""Copy a recording and cut the copy at a moment of its latest epoch, as if recording had stopped
there.

    python scripts/cut_recording.py SOURCE DEST SESSION_TIME

SOURCE is only ever read: it is copied byte for byte (no SQLite connection is opened on it), and
the script fails if its size or modified time changed. It refuses a SOURCE with a -wal, -shm or
-journal file beside it (a byte copy could then be inconsistent), a DEST that exists, and a DEST in
SOURCE's directory (where it could pass for one of SOURCE's own files). On any failure DEST is
removed, so a full, uncut copy is never left behind.

SESSION_TIME must fall within the latest epoch's recorded time range; the script prints that
epoch's session type and time range.

In DEST only it deletes every row of the latest epoch with session_time > SESSION_TIME, with their per-wheel, per-sector, car-state
and setup rows. Forecast and event generations written after SESSION_TIME in the latest epoch are deleted too.
"""

import os
import shutil
import sqlite3
import sys


def stamp(path):
    s = os.stat(path)
    return s.st_size, s.st_mtime_ns


def trim_generations(conn, tables, t, last, single_epoch):
    present = {
        row[0] for row in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table'")
    }
    tables = [table for table in tables if table in present]
    if not tables:
        return
    union = " UNION ALL ".join(
        f"SELECT generation, session_time FROM {table}" for table in tables
    )
    gens = conn.execute(
        f"SELECT generation, MAX(session_time) FROM ({union}) "
        "WHERE generation IS NOT NULL GROUP BY generation ORDER BY generation DESC"
    ).fetchall()
    if single_epoch:
        drop = [gen for gen, gen_t in gens if gen_t is not None and gen_t > t]
    else:
        prev_t = last
        drop = []
        for gen, gen_t in gens:
            if gen_t is None or gen_t <= t or gen_t > prev_t + 1.0:
                break
            drop.append(gen)
            prev_t = gen_t
        if drop and len(drop) == len(gens):
            # Forecast and event tables carry no epoch column; never wipe the earliest generation
            # in a multi-epoch recording when it may belong to an earlier epoch.
            kept = drop.pop()
            print(
                f"note: kept earliest {'/'.join(tables)} generation {kept} "
                "(multi-epoch recording; generation has no epoch column)"
            )
    if drop:
        placeholders = ",".join("?" for _ in drop)
        for table in tables:
            conn.execute(f"DELETE FROM {table} WHERE generation IN ({placeholders})", drop)


def epoch_session_kinds(conn, s_from, s_to):
    kinds = set(
        conn.execute(
            "SELECT DISTINCT session_type, session_number FROM session WHERE id >= ? AND id < ?",
            (s_from, s_to),
        ).fetchall()
    )
    if not kinds:
        row = conn.execute(
            "SELECT session_type, session_number FROM session WHERE id < ? ORDER BY id DESC LIMIT 1",
            (s_to,),
        ).fetchone()
        kinds.add(row if row is not None else (None, None))
    return kinds


def cut(conn, t):
    all_epochs = conn.execute(
        "SELECT id, telemetry_from, session_from, standings_from FROM epoch ORDER BY id"
    ).fetchall()
    if not all_epochs:
        raise SystemExit("recording has no epochs")
    epochs = len(all_epochs)
    epoch, telemetry_from, session_from, standings_from = all_epochs[-1]
    first_tel_from, first_s_from, first_st_from = all_epochs[0][1:]
    has_pre_epoch = any(
        conn.execute(f"SELECT 1 FROM {table} WHERE id < ? LIMIT 1", (from_id,)).fetchone()
        is not None
        for table, from_id in (
            ("telemetry", first_tel_from),
            ("session", first_s_from),
            ("standings", first_st_from),
        )
    )
    single_epoch = epochs == 1 and not has_pre_epoch
    firsts, lasts = [], []
    for table, from_id in (
        ("session", session_from),
        ("telemetry", telemetry_from),
        ("standings", standings_from),
    ):
        lo, hi = conn.execute(
            f"SELECT MIN(session_time), MAX(session_time) FROM {table} WHERE id >= ?",
            (from_id,),
        ).fetchone()
        if lo is not None:
            firsts.append(lo)
        if hi is not None:
            lasts.append(hi)
    first = min(firsts) if firsts else None
    last = max(lasts) if lasts else None
    latest_kinds = set(
        conn.execute(
            "SELECT DISTINCT session_type, session_number FROM session WHERE id >= ?",
            (session_from,),
        ).fetchall()
    )
    kind_row = conn.execute(
        "SELECT session_type FROM session WHERE id >= ? AND session_type IS NOT NULL "
        "ORDER BY id DESC LIMIT 1",
        (session_from,),
    ).fetchone()
    kind = kind_row[0] if kind_row is not None else None
    first_tel_t = conn.execute(
        "SELECT MIN(session_time) FROM telemetry WHERE id >= ?", (telemetry_from,)
    ).fetchone()[0]
    prev_tel = conn.execute(
        "SELECT id, session_time FROM telemetry WHERE id < ? ORDER BY id DESC LIMIT 1",
        (telemetry_from,),
    ).fetchone()
    prev_tel_id, prev_tel_t = prev_tel if prev_tel is not None else (None, None)
    latest_carried = None
    if not single_epoch:
        row = conn.execute(
            "SELECT session_type, session_number FROM session WHERE id < ? ORDER BY id DESC LIMIT 1",
            (session_from,),
        ).fetchone()
        latest_carried = row if row is not None else (None, None)
    # Check whether any earlier epoch that shares prev_tel_id can carry one of latest_kinds:
    # - telemetry-less earlier epochs (e_tel_from == telemetry_from) have no telemetry time bound
    # - prev_tel's own epoch can stamp its own kinds at/after prev_tel_t, or the carried-over kind
    #   immediately before it with an earlier clock (so carried in latest_kinds is ambiguous)
    ambiguous_pre_tel = not latest_kinds
    prev_tel_own_kinds = set()
    carried = None
    if not ambiguous_pre_tel and not single_epoch:
        if has_pre_epoch and prev_tel_id is None:
            ambiguous_pre_tel = True
        prev_tel_epoch = None
        for i, (_, e_tel_from, e_s_from, _) in enumerate(all_epochs[:-1]):
            next_s_from = all_epochs[i + 1][2]
            if e_tel_from == telemetry_from:
                if epoch_session_kinds(conn, e_s_from, next_s_from) & latest_kinds:
                    ambiguous_pre_tel = True
                    break
            elif prev_tel_id is not None and e_tel_from <= prev_tel_id:
                prev_tel_epoch = (e_s_from, next_s_from)
        if not ambiguous_pre_tel and prev_tel_id is not None:
            if prev_tel_epoch is None:
                ambiguous_pre_tel = True
            else:
                e_s_from, next_s_from = prev_tel_epoch
                prev_tel_own_kinds = epoch_session_kinds(conn, e_s_from, next_s_from)
                row = conn.execute(
                    "SELECT session_type, session_number FROM session WHERE id < ? "
                    "ORDER BY id DESC LIMIT 1",
                    (e_s_from,),
                ).fetchone()
                carried = row if row is not None else (None, None)
                if carried in latest_kinds or (
                    (prev_tel_own_kinds & latest_kinds) and prev_tel_t is None
                ):
                    ambiguous_pre_tel = True
    print(f"cutting epoch {epoch} ({kind}, {first} to {last} s) at session time {t}")
    if first is None or not first <= t <= last:
        raise SystemExit("SESSION_TIME isn't within the latest epoch")
    # Capture the next telemetry timestamp after each latest-epoch setup before deleting telemetry,
    # so start-of-epoch carried-over pre-scoring setups remain identifiable even on the last kept row.
    next_tel_t = {}
    if not single_epoch:
        for (row_tel_id,) in conn.execute(
            "SELECT DISTINCT telemetry_id FROM setup_set WHERE telemetry_id >= ?",
            (telemetry_from,),
        ).fetchall():
            nxt = conn.execute(
                "SELECT session_time FROM telemetry "
                "WHERE id > ? AND session_time IS NOT NULL ORDER BY id LIMIT 1",
                (row_tel_id,),
            ).fetchone()
            if nxt is not None:
                next_tel_t[row_tel_id] = nxt[0]
    conn.execute("DELETE FROM telemetry WHERE id >= ? AND session_time > ?", (telemetry_from, t))
    conn.execute("DELETE FROM session WHERE id >= ? AND session_time > ?", (session_from, t))
    conn.execute("DELETE FROM standings WHERE id >= ? AND session_time > ?", (standings_from, t))
    conn.execute(
        "DELETE FROM telemetry_wheel WHERE telemetry_id >= ? "
        "AND telemetry_id NOT IN (SELECT id FROM telemetry WHERE id >= ?)",
        (telemetry_from, telemetry_from),
    )
    conn.execute(
        "DELETE FROM car_state WHERE (telemetry_id >= ? AND session_time > ?) "
        "OR (telemetry_id >= ? AND telemetry_id NOT IN (SELECT id FROM telemetry WHERE id >= ?))",
        (telemetry_from, t, telemetry_from, telemetry_from),
    )
    conn.execute(
        "DELETE FROM session_sector WHERE session_id >= ? "
        "AND session_id NOT IN (SELECT id FROM session WHERE id >= ?)",
        (session_from, session_from),
    )
    conn.execute(
        "DELETE FROM standing_sector WHERE standing_id >= ? "
        "AND standing_id NOT IN (SELECT id FROM standings WHERE id >= ?)",
        (standings_from, standings_from),
    )
    conn.execute(
        "DELETE FROM setup_set "
        "WHERE (telemetry_id IS NOT NULL AND telemetry_id NOT IN (SELECT id FROM telemetry)) "
        "OR (player_telemetry_id IS NOT NULL AND player_telemetry_id NOT IN (SELECT id FROM telemetry))"
    )
    # Every setup_set records MAX(telemetry.id): handle setups stamped with surviving telemetry
    # (guarding start-of-epoch carried-over pre-scoring rows) and pre-telemetry setups.
    if single_epoch:
        conn.execute("DELETE FROM setup_set WHERE session_time > ?", (t,))
    else:
        drop_setups = []
        latest_setups = conn.execute(
            "SELECT id, telemetry_id, session_time, session_type, session_number "
            "FROM setup_set WHERE telemetry_id >= ? ORDER BY id ASC",
            (telemetry_from,),
        ).fetchall()
        suffix_min_t = [None] * len(latest_setups)
        min_after = None
        for i in range(len(latest_setups) - 1, -1, -1):
            suffix_min_t[i] = min_after
            row_t = latest_setups[i][2]
            if row_t is not None and (min_after is None or row_t < min_after):
                min_after = row_t
        scoring_seen = False
        for i, (row_id, row_tel_id, row_t, row_kind, row_num) in enumerate(latest_setups):
            row_key = (row_kind, row_num)
            if row_t is None or row_t <= t:
                if row_t is not None and row_key != latest_carried:
                    scoring_seen = True
                continue
            if not scoring_seen and row_key == latest_carried:
                if row_key not in latest_kinds or row_t > last + 1.0:
                    continue
                if row_tel_id in next_tel_t and row_t > next_tel_t[row_tel_id] + 1.0:
                    continue
                if suffix_min_t[i] is not None and suffix_min_t[i] < row_t - 1.0:
                    continue
            else:
                scoring_seen = True
            drop_setups.append(row_id)
        if not ambiguous_pre_tel:
            # Before the latest epoch writes telemetry, write_setup stamps prev_tel_id (MAX prior
            # telemetry.id, or NULL). Walk chronologically: once a row cannot belong to prev_tel's
            # epoch (different kind or clock reset below prev_tel_t), it and later rows with
            # prev_tel_id have left prev_tel's epoch.
            upper = first_tel_t + 1.0 if first_tel_t is not None else None
            left_prev_tel_epoch = prev_tel_id is None
            for row_id, row_t, row_kind, row_num in conn.execute(
                "SELECT id, session_time, session_type, session_number "
                "FROM setup_set WHERE telemetry_id IS ? ORDER BY id ASC",
                (prev_tel_id,),
            ).fetchall():
                row_key = (row_kind, row_num)
                if not left_prev_tel_epoch and row_key != carried and (
                    row_key not in prev_tel_own_kinds
                    or (prev_tel_t is not None and row_t is not None and row_t < prev_tel_t - 1.0)
                ):
                    left_prev_tel_epoch = True
                if (
                    left_prev_tel_epoch
                    and row_key in latest_kinds
                    and row_t is not None
                    and row_t > t
                    and (upper is None or row_t <= upper)
                ):
                    drop_setups.append(row_id)
        if drop_setups:
            placeholders = ",".join("?" for _ in drop_setups)
            conn.execute(f"DELETE FROM setup_set WHERE id IN ({placeholders})", drop_setups)
    conn.execute("DELETE FROM setup WHERE setup_set_id NOT IN (SELECT id FROM setup_set)")
    # Forecast and event rows carry the session time they were read at, not an epoch: drop newest
    # generations written after the cut in the latest epoch
    trim_generations(conn, ("forecast",), t, last, single_epoch)
    trim_generations(conn, ("event_session", "event_rule"), t, last, single_epoch)
    later = conn.execute(
        "SELECT COUNT(*) FROM telemetry WHERE id >= ? AND session_time > ?", (telemetry_from, t)
    ).fetchone()[0]
    assert later == 0
    fk_errors = conn.execute("PRAGMA foreign_key_check").fetchall()
    assert not fk_errors, fk_errors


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
        if stamp(source) != before:
            raise SystemExit("SOURCE changed")
    except BaseException:
        if os.path.exists(dest):
            os.remove(dest)
        raise

    print("source unchanged")


if __name__ == "__main__":
    main()
