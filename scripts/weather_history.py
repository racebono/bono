r"""Builds the weather model's shipped calibration history (src/engineer/weather/shipped_history.jsonl)
from the calibration recordings: one SessionLog (src/engineer/weather/history.rs) per JSON line.

Usage: python scripts/weather_history.py <data_dir> <out.jsonl>
  e.g. python scripts/weather_history.py D:\LMUData src/engineer/weather/shipped_history.jsonl

Reads every <data_dir>\weather\NN*\telemetry.db and <data_dir>\real\telemetry.db, read-only: a
database whose -wal file holds data (run 23) is copied with it to a temporary folder first, every
other one is opened as immutable. Nothing under <data_dir> is written.

Sessions kept: those with any rain or wetness, each once (a weekend's database repeats its earlier
sessions), minus the real weekend's practice (an online 3-minute session whose only rain is a value
left over from the previous load). These recordings predate the `raining` and `game_build` columns
and the wet-start rules, so:
  - raining: from the run's api_log.jsonl (the web API polled every 2 s); 0 throughout for runs
    11-15 (no log, the plugin's rain 0 all session); unknown (null) for runs 01-10 and the real race;
  - the game build, the wet-start setting and "timescaled weather": from each run's notes.txt.
The series are downsampled, and lengths read, as Bono's own extraction does (history.rs)."""
import glob, json, os, re, shutil, sqlite3, sys, tempfile

STEPS = [0.0, 0.05, 0.125, 0.4, 0.6, 1.0]
LEVELS = [0.0, 0.05, 0.15, 0.30, 0.50, 1.00]
# The "wet at start" setting's stored value, from each run's notes.txt; every other weather run's
# notes say "Seco" (dry, 0). The real race's is unknown.
WET_START = {"11": 73, "12": 26, "13": 70, "14": 86, "15": 93, "18": 73, "23": 99, "24": 72, "25": 89}
# history.rs's downsampling
LOAD_S, RAINING_MOVE, RAINING_GAP_S, TEMP_MOVE_C, SLOW_GAP_S = 0.5, 0.002, 30.0, 0.1, 300.0
API_SESSION = {"practice": "PRACTICE1", "qualifying": "QUALIFY1", "race": "RACE1"}

nearest = lambda value, table: min(range(len(table)), key=lambda i: abs(value - table[i]))


def keep(series, t, value, min_move, max_gap):
    """history.rs's `keep`: a sample is kept when it moved min_move or max_gap passed"""
    if not series:
        series.append([t, value])
    elif len(series) == 1 and t <= series[0][0] + LOAD_S:
        series[0][1] = value
    elif abs(value - series[-1][1]) >= min_move or t - series[-1][0] >= max_gap:
        series.append([t, value])


def keep_change(series, t, value):
    """history.rs's `keep_change`"""
    if not series:
        series.append([t, value])
    elif len(series) == 1 and t <= series[0][0] + LOAD_S:
        series[0][1] = value
    elif series[-1][1] != value:
        series.append([t, value])


def connect(db, scratch):
    wal = db + "-wal"
    if os.path.exists(wal) and os.path.getsize(wal) > 0:
        folder = tempfile.mkdtemp(dir=scratch)
        shutil.copy(db, folder)
        shutil.copy(wal, folder)
        return sqlite3.connect(os.path.join(folder, os.path.basename(db)))
    return sqlite3.connect("file:" + db.replace(os.sep, "/") + "?immutable=1", uri=True)


def notes_of(folder):
    path = os.path.join(folder, "notes.txt")
    return open(path, encoding="utf-8").read() if os.path.exists(path) else ""


def api_raining(folder, session_type, t_first, t_end):
    """(t, raining) polls of the session from api_log.jsonl, as rainc_extract.py; None without a log"""
    path = os.path.join(folder, "api_log.jsonl")
    if not os.path.exists(path):
        return None
    points, last = [], None
    for line in open(path, encoding="utf-8"):
        if not line.strip():
            continue
        r = json.loads(line)
        if r.get("t") is None or r.get("raining") is None:
            continue
        if r.get("session") not in (None, API_SESSION[session_type]):
            continue
        if not (t_first <= r["t"] <= t_end + 5) or (last is not None and r["t"] <= last):
            continue
        points.append([r["t"], r["raining"]])
        last = r["t"]
    return points


def sessions(db, folder, run, seen, scratch):
    conn = connect(db, scratch)
    notes = notes_of(folder)
    build = re.search(r"build (\d+)", notes, re.I)
    timescaled = re.search(r"timescaled weather\b[^\n]*?\b(On|Off)\b", notes, re.I)
    rule = conn.execute(
        "SELECT value FROM event_rule WHERE name = 'time_scale' AND session_type IS NULL "
        "AND generation = (SELECT max(generation) FROM event_rule)").fetchone() \
        if conn.execute("SELECT 1 FROM sqlite_master WHERE name = 'event_rule'").fetchone() else None
    generation = conn.execute("SELECT max(generation) FROM forecast").fetchone()[0]
    out = []
    for epoch, session_type in conn.execute(
            "SELECT DISTINCT epoch, session_type FROM session ORDER BY epoch").fetchall():
        if epoch in seen or (run == "real" and session_type == "practice"):
            continue
        rows = conn.execute(
            "SELECT session_time, rain, track_wetness_average, track_temperature, time_of_day, "
            "time_remaining, phase, vehicle_count, ambient_temperature, track FROM session "
            "WHERE epoch = ? AND session_time IS NOT NULL ORDER BY id", (epoch,)).fetchall()
        while rows and not rows[0][7]:  # rows before the cars load carry the last session's values
            rows = rows[1:]
        if not any((r[1] or 0) > 0 or (r[2] or 0) > 0 for r in rows):
            continue
        seen.add(epoch)
        green = next((r for r in rows if r[6] == "green"), None) if session_type == "race" else None
        clock_start, length = (green[0], green[5]) if green else \
            (0.0, max(r[0] + r[5] for r in rows if r[5]))
        t_first, t_end = rows[0][0], rows[-1][0]

        levels, steps, track_c, air_c, time_of_day, cars = [], [], [], [], [], []
        for t, rain, wet, track, tod, _, _, count, amb, _ in rows:
            keep_change(levels, t, nearest(rain or 0.0, LEVELS))
            if wet is not None:
                keep_change(steps, t, nearest(wet, STEPS))
            if track is not None:
                keep(track_c, t, round(track, 2), TEMP_MOVE_C, SLOW_GAP_S)
            if amb is not None:
                keep(air_c, t, round(amb, 2), TEMP_MOVE_C, SLOW_GAP_S)
            if tod is not None:
                keep(time_of_day, t, round(tod, 1), float("inf"), SLOW_GAP_S)
            if count is not None:
                keep_change(cars, t, count)

        polls = api_raining(folder, session_type, t_first, t_end) if run != "real" else None
        raining_from = "api_log.jsonl"
        if polls is None and all(level == 0 for t, level in levels):
            # No log, and the plugin read 0 all session: raining stayed under 0.001 (runs 11-15)
            polls = [[r[0], 0.0] for r in rows] + [[t_end, 0.0]]
            raining_from = "0 (plugin rain 0 throughout)"
        elif polls and polls[0][0] > t_first + 30 and polls[0][1] < 0.05 and levels[0][1] == 0:
            # The log started late (run 16, from 695 s): raining is 0 until 10 s before the plugin's
            # first rain, 0.001 at it, then rises to the first poll, as rainc_extract.py
            on = next((t for t, level in levels if level > 0 and t < polls[0][0]), None)
            before = [[t_first, 0.0]] + ([[on - 10.0, 0.0], [on, 0.001]] if on is not None else [])
            polls = [p for p in before if p[0] < polls[0][0]] + polls
            raining_from = f"api_log.jsonl from {polls[len(before)][0]:.0f} s, the plugin's rain before"
        raining = None
        if polls:
            raining = []
            for t, value in polls:
                keep(raining, t, value, RAINING_MOVE, RAINING_GAP_S)
            raining = [[round(t, 2), round(v, 5)] for t, v in raining]
        else:
            raining_from = "unknown"

        forecast = conn.execute(
            "SELECT session_fraction, sky, rain_chance, temperature, humidity FROM forecast "
            "WHERE generation = ? AND session_type = ? AND session_fraction IS NOT NULL "
            "ORDER BY session_fraction", (generation, session_type)).fetchall()
        wet_start = None if run == "real" else float(WET_START.get(run, 0))
        rounded = lambda series: [[round(t, 2), v] for t, v in series]
        out.append((f"{os.path.basename(folder)}:{session_type}", raining_from, {
            "track": next((r[9] for r in rows if r[9]), None),
            "session_type": session_type,
            "length_s": length,
            "clock_start_s": clock_start,
            "end_s": t_end,
            "game_build": int(build.group(1)) if build else None,
            "time_scale": rule[0] if rule else None,
            "timescaled_weather": {"on": "1", "off": "0"}[timescaled.group(1).lower()] if timescaled else None,
            "wet_start": wet_start,
            "forecast": [{"fraction": f, "sky": sky if sky is not None else 0,
                          "rain_chance": chance if chance is not None else 0.0,
                          "air_c": air if air is not None else 20.0,
                          "humidity": humidity if humidity is not None else 0.55}
                         for f, sky, chance, air, humidity in forecast],
            "levels": rounded(levels),
            "raining": raining,
            "steps": rounded(steps),
            "track_c": rounded(track_c),
            "air_c": rounded(air_c),
            "time_of_day": rounded(time_of_day),
            "cars": rounded(cars),
            "calibration": True,
        }))
    conn.close()
    return out


if __name__ == "__main__":
    data_dir, out_path = sys.argv[1], sys.argv[2]
    folders = sorted(glob.glob(os.path.join(data_dir, "weather", "[0-9][0-9]*"))) + [os.path.join(data_dir, "real")]
    seen, logs = set(), []
    with tempfile.TemporaryDirectory() as scratch:
        for folder in folders:
            db = os.path.join(folder, "telemetry.db")
            if not os.path.exists(db):
                print("no telemetry.db in", folder)
                continue
            name = os.path.basename(folder)
            run = "real" if name == "real" else name[:2]
            logs += sessions(db, folder, run, seen, scratch)
    with open(out_path, "w", encoding="utf-8", newline="\n") as out:
        for key, raining_from, log in logs:
            out.write(json.dumps(log, separators=(",", ":"), ensure_ascii=False) + "\n")
            changes = len(log["steps"]) - 1
            print(f"{key:42s} {log['end_s']:7.0f} s  levels {len(log['levels']):2d}  steps {changes:2d}"
                  f"  build {log['game_build']}  wet start {log['wet_start']}  raining: {raining_from}")
    print(f"{len(logs)} sessions written to {out_path}")
