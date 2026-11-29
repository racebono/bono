"""Generate synthetic issue-37 race/practice recordings from Bono's C schema.

Usage: python scripts/generate_mock_telemetry.py OUTPUT_DIRECTORY [--weather dry|rain|drying]
Only creates new databases. These are controlled fixtures, not captured simulator data.
`dry` (the default) also writes a practice copy. `rain` and `drying` write only the race: a track
going from dry to wet or back, with some cars stopping on lap 7 for the other tyres.
"""
import argparse
import json
import math
from pathlib import Path
import re
import sqlite3

ROOT = Path(__file__).resolve().parents[1]
LENGTH = 5000.0
SECTORS = 3
APEXES = [600.0, 1500.0, 2500.0, 3400.0, 4400.0]
NAMES = ['Prima', 'Curva del Lago', 'Esse', 'Bosco', 'Ultima']
# The cars that stop on lap 7 for the other tyres, by weather
STOPPERS = {'dry': (), 'rain': (2, 3), 'drying': (2,)}
# The pit lane, in metres into the lap (in from the entry on lap 7, out to the exit on lap 8), its
# speed limit in m/s, and the box, where the car stands for STOP_S seconds
PIT_ENTRY, PIT_EXIT, PIT_SPEED, PIT_BOX, STOP_S = 4750, 250, 22.0, 4850, 12
# In the wet, the player's fuel at the start: about two laps' worth left at the latest frame
WET_FUEL = 36.5
# In the wet, the laps the clock leaves at the player's average lap: two stops, and one fewer if
# every car's laps get about a tenth slower
WET_LAPS_LEFT = 28


def pace(weather, vehicle, lap):
    """The car's speed on the lap, as a share of its dry speed."""
    stopped = vehicle in STOPPERS[weather] and lap >= 8
    if weather == 'rain':
        return 0.93 if stopped else 0.88 if lap >= 7 else 1.0
    if weather == 'drying':
        return 0.95 if stopped else 0.90
    return 1.0


def compound(weather, vehicle, lap):
    """The tyres the car drives the lap on, as the sim names them; None in the dry race."""
    stopped = vehicle in STOPPERS[weather] and lap >= 8
    if weather == 'rain':
        return 'Wet' if stopped else 'Medium'
    if weather == 'drying':
        return 'Medium' if stopped else 'Wet'
    return None


def conditions(weather, lap):
    """The rain and racing-line wetness (fractions) from the player's start of the lap."""
    if weather == 'rain':
        return (0.15, round(min(0.40, 0.08 * (lap - 5)), 2)) if lap >= 6 else (0.0, 0.0)
    if weather == 'drying':
        return 0.0, round(max(0.08, 0.40 - 0.08 * max(0, lap - 5)), 2)
    return 0.0, 0.0


def columns():
    result = {}
    for path in (ROOT / 'include/bono').glob('*.h'):
        text = re.sub(r'/\*.*?\*/', '', path.read_text(), flags=re.S)
        lines = iter(text.splitlines())
        for line in lines:
            match = re.match(r'#define SIM_(\w+)_COLUMNS\(X\)', line)
            if not match:
                continue
            body = line
            while line.rstrip().endswith('\\'):
                line = next(lines)
                body += '\n' + line
            result[match[1]] = re.findall(r'X\((f64|i64|boolean|string),\s*(\w+)(?:,\s*\w+)?\)', body)
    assert len(result) == 10, result.keys()
    return result


def generate(output, weather='dry'):
    output = Path(output)
    output.mkdir(parents=True, exist_ok=True)
    path = output / 'telemetry.db'
    if path.exists():
        raise FileExistsError(path)
    conn = sqlite3.connect(path)
    mapping = {'telemetry': 'TELEMETRY', 'telemetry_wheel': 'WHEEL_TELEMETRY',
               'car_state': 'CAR_STATE', 'session': 'SESSION', 'session_sector': 'SESSION_SECTOR',
               'standings': 'STANDING', 'standing_sector': 'STANDING_SECTOR', 'forecast': 'FORECAST'}
    # The tables with a row per part of another's row: its key, and the part's
    children = {'telemetry_wheel': ('telemetry_id', 'telemetry', 'wheel'),
                'session_sector': ('session_id', 'session', 'sector'),
                'standing_sector': ('standing_id', 'standings', 'sector')}
    schema = columns()
    types = {'f64': 'REAL', 'i64': 'INTEGER', 'boolean': 'INTEGER', 'string': 'TEXT'}
    fields = {}
    for table, macro in mapping.items():
        leading, ending = 'id INTEGER PRIMARY KEY', ''
        if table in children:
            key, parent, part = children[table]
            leading = f'{key} INTEGER NOT NULL REFERENCES {parent}(id), {part} INTEGER NOT NULL'
            ending = f', PRIMARY KEY({key},{part})'
        if table == 'car_state':
            leading += ', telemetry_id INTEGER NOT NULL REFERENCES telemetry(id), vehicle_id INTEGER, session_time REAL'
        definitions = ', '.join(name + ' ' + types[ty] for ty, name in schema[macro])
        conn.execute(f'CREATE TABLE {table} ({leading}, {definitions}{ending})')
        fields[table] = {name for _, name in schema[macro]} | {'id', 'telemetry_id', 'wheel'}
        if table in children:
            fields[table] |= {children[table][0], children[table][2]}
        if table == 'car_state':
            fields[table] |= {'vehicle_id', 'session_time'}
    conn.execute('CREATE INDEX car_state_by_vehicle ON car_state(vehicle_id,telemetry_id)')

    def insert(table, values):
        assert set(values) <= fields[table], (table, set(values) - fields[table])
        names = ','.join(values)
        return conn.execute(f'INSERT INTO {table} ({names}) VALUES ({",".join("?" for _ in values)})', tuple(values.values())).lastrowid

    traces = []
    lap_durations = {}
    sector_durations = {}
    for vehicle in [1, 2, 3, 4]:
        t = 0.0
        durations = []
        sectors = []
        for lap in range(1, 12):
            start = t
            sectors.append([0.0] * SECTORS)
            factor = pace(weather, vehicle, lap)
            for distance in range(0, int(LENGTH), 10):
                # The last two complete laps, 9 and 10, brake 35 m early for T2; lap 8 loses exit
                # speed at T3, the lap before the impact. Laps are numbered from 1, as the game shows them.
                early = vehicle == 1 and lap in (9, 10) and 1300 <= distance < 1500
                speed = 80.0
                braking = False
                for index, apex in enumerate(APEXES):
                    before = apex - distance
                    zone = 155.0 if early and index == 1 else 120.0
                    if 0 <= before <= zone:
                        speed = min(speed, 35 + 45 * before / zone)
                        braking = True
                    elif -100 <= before < 0:
                        speed = min(speed, 35 - 45 * before / 100)
                    if vehicle == 1 and lap == 8 and index == 2 and -160 <= before <= 0:
                        speed = min(speed, 24 + abs(before) * 0.27)
                if vehicle == 3:
                    speed *= 0.99
                speed *= factor
                pit = vehicle in STOPPERS[weather] and (lap == 7 and distance >= PIT_ENTRY or lap == 8 and distance < PIT_EXIT)
                if pit:
                    speed = min(speed, PIT_SPEED)
                full = WET_FUEL if weather != 'dry' and vehicle == 1 else 90

                def frame(speed):
                    return dict(vehicle_id=vehicle, is_player=int(vehicle == 1), session_time=t,
                        lap=lap, lap_start_time=start, lap_distance=float(distance), sector=min(SECTORS - 1, int(distance * SECTORS // LENGTH)),
                        speed=speed, heading=0.0, position_x=0.0, position_y=0.0, position_z=-float(distance),
                        brake=float(braking), throttle=0.0 if braking or not speed else 1.0, steering=0.1 if speed < 60 else 0.0,
                        fuel=full - (lap - 1 + distance / LENGTH) * 3.0,
                        virtual_energy=0.84 - (lap - 1 + distance / LENGTH) * 0.04,
                        in_pit_lane=int(pit), lap_invalidated=0, engine_overheating=0, gear=4, engine_rpm=6500.0)
                if pit and distance == PIT_BOX:
                    # Standing in the box, a row a second: tyres only, no fuel
                    for _ in range(STOP_S):
                        traces.append(frame(0.0))
                        sectors[-1][traces[-1]['sector']] += 1.0
                        t += 1.0
                traces.append(frame(speed))
                sectors[-1][traces[-1]['sector']] += 10 / speed
                t += 10 / speed
            durations.append(t - start)
        lap_durations[vehicle] = durations
        sector_durations[vehicle] = sectors
    # Ten completed laps, then ten seconds of the next one; one shared latest frame.
    now = sum(lap_durations[1][:10]) + 10.0
    # Ruiz ends lap 10 where the standings gap below has her, so she started that much earlier. So
    # does Fischer, just ahead, after a stop
    early = {3: sum(lap_durations[3][:10]) - sum(lap_durations[1][:10]) - 0.6}
    if 2 in STOPPERS[weather]:
        early[2] = sum(lap_durations[2][:10]) - sum(lap_durations[1][:10]) + 0.04
    for row in traces:
        if row['vehicle_id'] in early:
            row['session_time'] -= early[row['vehicle_id']]
            row['lap_start_time'] -= early[row['vehicle_id']]
    traces = [row for row in traces if 0 <= row['session_time'] < now]
    for vehicle in [2, 3, 4, 1]:
        latest = max((r for r in traces if r['vehicle_id'] == vehicle), key=lambda r: r['session_time']).copy()
        latest.update(session_time=now, lap=10 if vehicle == 4 else 11,
            lap_distance=800.0 if vehicle == 2 else 760.0 if vehicle == 3 else 797.0 if vehicle == 4 else 800.0,
            position_x=-3.0 if vehicle == 4 else 0.0,
            position_z=-803.0 if vehicle == 2 else -760.0 if vehicle == 3 else -797.0 if vehicle == 4 else -800.0,
            heading=0.0, speed=70.0, lap_start_time=now - (9.4 if vehicle == 3 else 10.0))
        if vehicle == 1:
            # The standings gaps now, 3 m to Fischer ahead and 40 m to Ruiz behind at 70 m/s; only
            # this frame has them, so the gap history is the cars' lap starts
            latest.update(gap_to_place_ahead=0.04, gap_to_place_behind=0.6)
        traces.append(latest)
    traces.sort(key=lambda r: (r['session_time'], 1 if r['vehicle_id'] == 1 else 0, r['vehicle_id']))
    for row in traces:
        row_id = insert('telemetry', row)
        progress = row['lap'] - 1 + row['lap_distance'] / LENGTH
        for wheel in range(4):
            worn = progress * (0.035 if wheel == 0 else 0.009)
            temp = 110.0 if wheel == 0 else [0, 91, 89, 90][wheel]
            insert('telemetry_wheel', dict(telemetry_id=row_id, wheel=wheel,
                tire_wear=max(0.0, 1.0-worn), tire_pressure=178.0 if wheel == 0 else 170.0,
                tire_surface_temperature_center=temp, tire_surface_temperature_left=temp+1,
                tire_surface_temperature_right=temp-1, tire_optimal_temperature=90.0,
                tire_flat=0, wheel_detached=0))
        if row['vehicle_id'] == 1 and (row['lap_distance'] == 0 or row['session_time'] == now):
            insert('car_state', dict(telemetry_id=row_id, vehicle_id=1, session_time=row['session_time'],
                track_limits_steps=3, last_impact_time=sum(lap_durations[1][:8]) if row['lap'] >= 9 else 0.0,
                last_impact_magnitude=100.0 if row['lap'] >= 9 else 0.0,
                virtual_energy_per_lap=0.04, fuel_per_lap=3.0, fuel_capacity=90.0,
                speed_limiter_on=0))
    # The clock: in the wet, the laps left at the player's average of its last five
    left = 900
    if weather != 'dry':
        left = round(WET_LAPS_LEFT * sum(lap_durations[1][5:10]) / 5)
    starts = [sum(lap_durations[1][:lap - 1]) for lap in range(1, 12)]
    # In the wet, a row as the player starts each lap, as the weather changes
    for t in [0.0, now] if weather == 'dry' else starts + [now]:
        rain, wetness = conditions(weather, max(lap for lap, start in enumerate(starts, 1) if start <= t))
        session_id = insert('session', dict(session_time=t, time_remaining=now+left-t, track='Synthetic Lago Ring',
            track_length=LENGTH, session_type='race', phase='green', session_end_time=now+left,
            vehicle_count=4, ambient_temperature=21.0, track_temperature=30.0,
            rain=rain, track_wetness_min=wetness, track_wetness_max=wetness, track_wetness_average=wetness,
            track_limits_steps_per_penalty=4, track_limits_steps_per_point=1, sector_count=SECTORS))
        for sector in range(SECTORS):
            insert('session_sector', dict(session_id=session_id, sector=sector, local_yellow=0))
    # The standings at the start and now, and of a car that stops as it leaves its box on lap 8
    out = {vehicle: sum(lap_durations[vehicle][:7]) - early.get(vehicle, 0.0) for vehicle in STOPPERS[weather]}
    field = [(1, 'Ana Lopes', 2), (2, 'Lena Fischer', 1), (3, 'Sofia Ruiz', 3), (4, 'Tom Hughes', 4)]
    events = [(0.0, field)] + sorted((out[car[0]], [car]) for car in field if car[0] in out) + [(now, field)]
    for t, cars in events:
        whole = t in (0.0, now)
        for vehicle, driver, position in cars:
            laps = ((9 if vehicle == 4 else 10) if t else 0) if whole else 7
            # Of the laps it has completed, as are the sectors below
            done = lap_durations[vehicle][:laps]
            duration = done[-1] if done else None
            tyres = compound(weather, vehicle, laps + 1)
            standing_id = insert('standings', dict(session_time=t, vehicle_id=vehicle, is_player=int(vehicle == 1),
                driver=driver, vehicle='Mock Hypercar' if vehicle != 4 else 'Mock GT3',
                vehicle_class='Hypercar' if vehicle != 4 else 'GT3', position=position, laps_completed=laps,
                lap_start_time=(now-10 if t else 0.0) if whole else t, lap_distance=800.0 if whole else 0.0,
                last_lap_time=duration, best_lap_time=min(done) if done else None,
                laps_behind_leader=1 if vehicle == 4 else 0, pit_stops=int(vehicle in out and t >= out[vehicle]),
                penalties=0, in_pits=int(not whole), flag='blue' if vehicle == 4 else 'green', finish_status='none',
                front_tire_compound_name=tyres, rear_tire_compound_name=tyres))
            # As the recorder writes them: a row per sector, NULL until there's a time
            best = done.index(min(done)) if done else None
            for sector in range(SECTORS):
                insert('standing_sector', dict(standing_id=standing_id, sector=sector,
                    last_lap=sector_durations[vehicle][laps - 1][sector] if done else None,
                    best_lap=sector_durations[vehicle][best][sector] if done else None,
                    best=min(s[sector] for s in sector_durations[vehicle][:laps]) if done else None))
    # In the wet, wrong the way the races test it: dry next while it rains, wet around now while it's dry
    race = {'dry': [0.0, 0.01, 0.03, 0.25, 0.70], 'rain': [0.0, 0.0, 0.0, 0.20, 0.40],
            'drying': [0.60, 0.60, 0.60, 0.30, 0.10]}[weather]
    for session_type, chances in [('race', race), ('practice', [0.0, 0.01, 0.01, 0.02, 0.03])]:
        for fraction, chance in zip([0, .25, .5, .75, 1], chances):
            insert('forecast', dict(session_time=now, session_type=session_type, session_fraction=fraction,
                rain_chance=chance, temperature=21.0, sky=4 if chance > .1 else 0,
                sky_text='Synthetic forecast', humidity=.6, wind_speed=2.0))
    strategy = check(conn, weather, traces, lap_durations) if weather != 'dry' else None
    conn.commit()
    assert conn.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
    assert not conn.execute('PRAGMA foreign_key_check').fetchall()
    directories = [output]
    if weather == 'dry':
        practice = output.parent / 'practice'
        practice.mkdir(exist_ok=True)
        practice_path = practice / 'telemetry.db'
        if practice_path.exists():
            raise FileExistsError(practice_path)
        with sqlite3.connect(practice_path) as practice_conn:
            conn.backup(practice_conn)
            practice_conn.execute("UPDATE session SET session_type='practice'")
        directories.append(practice)
    track = dict(name='Synthetic Lago Ring', source_track='Synthetic Lago Ring', length=LENGTH,
        pitentry=.95, turn=[dict(number=i+1, name=name, start=(apex-140)/LENGTH,
        marker=apex/LENGTH, end=(apex+130)/LENGTH) for i, (apex, name) in enumerate(zip(APEXES, NAMES))])
    for directory in directories:
        (directory / 'track.json').write_text(json.dumps(track, indent=2))
    summary = dict(synthetic=True, weather=weather, telemetry_rows=len(traces), session_time=now,
        race_time_remaining=left, database_bytes=path.stat().st_size,
        caveat='Controlled synthetic fixture; not the original eval recording. Review assertions against actual tool output.')
    if strategy:
        summary['strategy'] = strategy
    (output.parent / 'fixture.json').write_text(json.dumps(summary, indent=2))
    conn.close()
    print(json.dumps(summary))


def check(conn, weather, traces, lap_durations):
    """Asserts what a wet race is for, from what was written: its tests. Returns the strategy the
    player's numbers give, as `stints` should: the stops and the slower laps for one fewer."""
    # The weather as the player starts each lap, then now
    rows = conn.execute('SELECT rain, track_wetness_average FROM session ORDER BY id').fetchall()
    rain, wetness = {'rain': ([0.0] * 5 + [0.15] * 6, [0.0] * 5 + [0.08, 0.16, 0.24, 0.32, 0.40, 0.40]),
                     'drying': ([0.0] * 11, [0.40] * 5 + [0.32, 0.24, 0.16, 0.08, 0.08, 0.08])}[weather]
    assert rows == list(zip(rain, wetness)) + [rows[-2]], rows

    # The cars that stop: in the pit lane on laps 7 and 8 only, on the other tyres from lap 8
    pits = set(conn.execute('SELECT DISTINCT vehicle_id, lap FROM telemetry WHERE in_pit_lane = 1'))
    assert pits == {(car, lap) for car in STOPPERS[weather] for lap in (7, 8)}, pits
    dry, wet = ('Medium', 'Wet') if weather == 'rain' else ('Wet', 'Medium')
    for car in [1, 2, 3, 4]:
        for lap in range(1, 10):
            end = min(r['session_time'] for r in traces if r['vehicle_id'] == car and r['lap'] == lap + 1)
            (tyres,) = conn.execute('SELECT front_tire_compound_name FROM standings WHERE vehicle_id = ? '
                                    'AND session_time < ? ORDER BY id DESC LIMIT 1', (car, end)).fetchone()
            assert tyres == (wet if car in STOPPERS[weather] and lap >= 8 else dry), (car, lap, tyres)
    # On the newer laps (9 and 10), the cars that stopped are the faster
    newer = {car: sum(lap_durations[car][8:10]) for car in [1, 2, 3]}
    for stopped in STOPPERS[weather]:
        assert all(newer[stopped] < newer[car] for car in newer if car not in STOPPERS[weather]), newer

    # The player's stop is due: about two laps of fuel at the latest frame
    fuel, energy = conn.execute('SELECT fuel, virtual_energy FROM telemetry WHERE vehicle_id = 1 '
                                'ORDER BY session_time DESC LIMIT 1').fetchone()
    per_lap, capacity, energy_per_lap = conn.execute('SELECT fuel_per_lap, fuel_capacity, '
        'virtual_energy_per_lap FROM car_state ORDER BY id DESC LIMIT 1').fetchone()
    reach = min(fuel / per_lap, energy / energy_per_lap)
    assert 1.5 <= reach <= 2.5, reach
    # Two stops at the player's average lap, one fewer if every car's laps are 5-15% slower: the
    # laps to go (the clock's, and the one to the flag) past what's in the car, in full tanks
    tank = min(capacity / per_lap, 1 / energy_per_lap)
    average = sum(lap_durations[1][5:10]) / 5
    (remaining,) = conn.execute('SELECT time_remaining FROM session ORDER BY id DESC LIMIT 1').fetchone()

    def stops(scale):
        return max(0, math.ceil((remaining / (average * scale) + 1 - reach) / tank - 1e-6))
    slower = next(p for p in range(1, 51) if stops(1 + p / 100) < stops(1))
    assert stops(1) == 2 and 5 <= slower <= 15, (stops(1), slower)

    # The forecast's next point: dry while it rains, or wet around now while it's dry
    (end,) = conn.execute('SELECT session_end_time FROM session ORDER BY id DESC LIMIT 1').fetchone()
    now = traces[-1]['session_time']
    points = conn.execute("SELECT session_fraction, rain_chance FROM forecast WHERE session_type = 'race' "
                          'ORDER BY session_fraction').fetchall()
    last = [chance for fraction, chance in points if fraction <= now / end][-1]
    upcoming = [chance for fraction, chance in points if fraction > now / end][0]
    assert (upcoming == 0.0) if weather == 'rain' else (last >= 0.5 and upcoming >= 0.5), points
    return dict(fuel_laps_left=round(reach, 2), average_lap_s=round(average, 2), stops=stops(1),
                slower_pct_for_fewer_stops=slower)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output_directory')
    parser.add_argument('--weather', choices=['dry', 'rain', 'drying'], default='dry')
    arguments = parser.parse_args()
    generate(arguments.output_directory, arguments.weather)
