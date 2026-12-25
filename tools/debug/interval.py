"""Read debugger counters and bounded histories. All raw evidence stays in the run."""
from collections import Counter
import json
import math
from pathlib import Path

from . import hitode_debug as debug

COUNTERS = ('frames', 'translated', 'apply', 'interpret', 'interpreter', 'rep_elements')


class RecordingError(ValueError):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def write(path, data):
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding='utf-8')


def begin(run, client):
    path = run / 'recording.json'
    if path.exists():
        previous = json.loads(path.read_text(encoding='utf-8'))
        if previous['started_unix_us'] == client.info['started_unix_us']:
            raise RecordingError('already_recording', 'A recording is already open. Use stop first.')
        path.rename(run / f"incomplete-{previous['unix_us']}.json")
    with path.open('x', encoding='utf-8') as stream:
        json.dump(client.info, stream)
    return {'recording': True, 'run': str(run), 'start_frame': int(client.info['frames'])}


def history(client, directory, start, end, slow=False):
    """Filter on the target clock, including when adb transit crosses a frame boundary."""
    seconds = math.ceil((end - start) / 1e6) + 2
    result = {}
    for key in (['timeline', 'samples', 'retirement'] if slow else ['timeline', 'samples']):
        raw = client.text(f'{key} {seconds}')
        lines = raw.splitlines()
        if key == 'samples':
            # Only claim the beginning was retained when we see a preceding
            # sample. A short span can also mean the sampler was off.
            retained = len(lines) > 1 and int(lines[1].split('\t', 1)[0]) <= start
        rows = [row for row in lines[1:] if row and start < int(row.split('\t', 1)[0]) <= end]
        body = '\n'.join(lines[:1] + rows)
        (directory / f'{key}.tsv').write_text(body + '\n', encoding='utf-8')
        result[key] = debug.table(body)
    samples = result['samples']
    frames = result['timeline']
    gaps = debug.frame_gaps(frames, 0)
    longest = max(gaps, key=lambda g: g[1], default=None)
    host = Counter(row['symbol'] for row in samples
                   if row['kind'] in ('Host', 'HostFromGuest') and row['symbol'] not in ('', '-'))
    kinds = Counter(row['kind'] for row in samples)
    hot = Counter(row['eip'] for row in samples if row['eip'] != '-')
    first = int(samples[0]['unix_us']) if samples else None
    last = int(samples[-1]['unix_us']) if samples else None
    summary = dict(timeline_rows=len(frames), gaps_over_100ms=sum(g[1] >= 100 for g in gaps),
                   longest_gap_ms=longest[1] if longest else None,
                   longest_gap_busy_pct=round(longest[2], 1) if longest else None,
                   samples=len(samples), sample_kinds=dict(kinds), hot_guest_units=dict(hot.most_common(5)),
                   hot_host_symbols=dict(host.most_common(5)), first_sample_us=first, last_sample_us=last,
                   sample_coverage='none' if not samples else 'start_retained' if retained else 'unknown_start')
    if slow and len(result['retirement']) > 1:
        first, last = result['retirement'][0], result['retirement'][-1]
        summary['retirement_seconds'] = (int(last['unix_us']) - int(first['unix_us'])) / 1e6
        summary['retired'] = {key: int(last[key]) - int(first[key]) for key in COUNTERS[1:]}
    return summary


def stop(run, client):
    path = run / 'recording.json'
    if not path.exists():
        raise RecordingError('not_recording', 'No recording is open. Use rec first.')
    before, after = json.loads(path.read_text(encoding='utf-8')), client.info
    if before['started_unix_us'] != after['started_unix_us'] or before['pid'] != after['pid']:
        raise RecordingError('session_changed', 'The game changed during recording. Use rec to start again.')
    start, end = int(before['unix_us']), int(after['unix_us'])
    if end <= start:
        raise ValueError('The target clock did not advance during recording')
    directory = run / f'interval-{start}'
    directory.mkdir(exist_ok=True)
    write(directory / 'start.json', before)
    write(directory / 'end.json', after)
    delta = {k: int(after[k]) - int(before[k]) for k in COUNTERS}
    if any(v < 0 for v in delta.values()):
        raise ValueError('Counters reset during recording')
    result = dict(recording=False, directory=str(directory), elapsed_s=(end - start) / 1e6,
                  delta=delta, **history(client, directory, start, end))
    write(directory / 'summary.json', result)
    path.unlink()
    return result


def triage(directory: Path, client, symptom, seconds, shot):
    directory.mkdir()
    info = client.info
    end = int(info['unix_us'])
    start = max(end - seconds * 1_000_000, int(info['started_unix_us']))
    write(directory / 'info.json', info)
    result = dict(symptom=symptom, directory=str(directory), frames=int(info['frames']),
                  last_frame_ms=(end-int(info['last_frame_us']))//1000 if int(info['last_frame_us']) else None,
                  last_step_ms=(end-int(info['last_step_us']))//1000 if int(info['last_step_us']) else None,
                  flags=[k for k in ('paused', 'sleeping', 'frozen') if info[k] == 'true'],
                  **history(client, directory, start, end, slow=symptom == 'slow'))
    errors = {}
    queries = {'stall': ['threads', 'gaps'], 'slow': ['modules', 'slow'],
               'graphics': ['d3d9', 'gaps'], 'audio': []}
    for key in [*queries[symptom], 'report']:
        try:
            text = client.text(key)
            if key == 'report':
                report = json.loads(text)
                write(directory / 'report.json', report)
                if symptom == 'audio':
                    result.update(audio=report['audio'], pcm=report['pcm'])
                if symptom == 'graphics':
                    result.update(width=report['width'], height=report['height'],
                                  frame_hash=report['frame_fnv1a64'], d3d9=report.get('d3d9'))
                if symptom == 'stall':
                    result.update(idle_waits=report['idle_waits'], guest_contexts=report['guest_contexts'])
            else:
                (directory / f'{key}.txt').write_text(text, encoding='utf-8')
        except (OSError, RuntimeError, ValueError, KeyError) as error:
            errors[key] = str(error)
            if isinstance(error, OSError) or 'no guest boundary' in str(error):
                break
    if symptom == 'graphics' and (directory / 'report.json').is_file():
        try:
            result['screenshot'] = shot()
        except (OSError, RuntimeError, ValueError) as error:
            errors['screenshot'] = str(error)
    result['partial'] = bool(errors)
    if errors:
        result['errors'] = errors
    write(directory / 'summary.json', result)
    return result


def describe(result):
    """The terminal view of summary.json."""
    def counts(values):
        return '  '.join(f'{key} {n}' for key, n in values.items())

    lines = []
    if 'delta' in result:
        lines.append(f"{result['elapsed_s']:.3f}s  {counts(result['delta'])}")
    else:
        flags = ', '.join(result['flags']) or 'running'
        lines.append(f"{result['symptom']}  {flags}  frames {result['frames']}")
        for key in ('last_frame_ms', 'last_step_ms', 'idle_waits', 'guest_contexts', 'frame_hash', 'screenshot'):
            if result.get(key) is not None:
                lines.append(f"{key}  {result[key]}")
        if 'audio' in result:
            audio = result['audio']
            lines.append(f"audio requested {audio['device_requested']}  running {audio['device_running']}")
            lines.append(counts({k: v for k, v in result['pcm'].items() if v}) or 'PCM counters all zero')
        if 'retired' in result:
            lines.append(f"{result['retirement_seconds']:.3f}s  {counts(result['retired'])}")
    if result['longest_gap_ms'] is not None:
        lines.append(f"longest frame gap {result['longest_gap_ms']:.1f}ms  busy {result['longest_gap_busy_pct']}%")
    lines.append(f"{result['samples']} samples  {result['sample_coverage']}  {counts(result['sample_kinds'])}")
    for key in ('hot_guest_units', 'hot_host_symbols'):
        if result[key]:
            lines.append(f"{key}  {counts(result[key])}")
    if result.get('partial'):
        lines.append('Partial evidence  ' + counts(result['errors']))
    lines.append(result['directory'])
    return '\n'.join(lines)
