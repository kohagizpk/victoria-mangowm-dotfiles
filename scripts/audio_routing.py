#!/usr/bin/env python3
"""Switch the default audio device and move existing streams, one by one.

PulseAudio/PipeWire-Pulse has no multi-stream transaction. This module sets
the default, lists the eligible streams, moves each with its own argv (no
shell pipeline), re-reads the server state and reports, per stream, whether
it really ended on the new device. Streams that vanished in the meantime are
neither failures nor retried; streams that appeared after the listing are
moved in one extra pass. The previous default and each stream's original
device are kept so the caller can undo on the streams that still exist.

CLI (used by the Quickshell mixer):
    audio_routing.py switch output|mic DEVICE_NAME   -> JSON result, exit 1 on failures
    audio_routing.py undo JSON_RESULT                -> JSON result
"""
import json
import subprocess
import sys

TIMEOUT = 4


def pactl(*args):
    result = subprocess.run(['pactl', *map(str, args)], capture_output=True, text=True, timeout=TIMEOUT)
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or 'Audio server unavailable')
    return result.stdout


def _kinds(mode):
    if mode == 'mic':
        return 'sources', 'source-outputs', 'source', 'set-default-source', 'get-default-source', 'move-source-output'
    if mode == 'output':
        return 'sinks', 'sink-inputs', 'sink', 'set-default-sink', 'get-default-sink', 'move-sink-input'
    raise ValueError('mode must be output or mic')


def _devices(mode):
    devices, *_ = _kinds(mode)
    return {item['index']: item['name'] for item in json.loads(pactl('-f', 'json', 'list', devices))}


def _streams(mode):
    _devices_kind, streams, device_key, *_ = _kinds(mode)
    result = {}
    for item in json.loads(pactl('-f', 'json', 'list', streams)):
        props = item.get('properties', {})
        # Peak detectors and monitors of the mixer itself are not user streams.
        if props.get('application.id') == 'org.PulseAudio.pavucontrol' and 'peak' in props.get('media.name', '').lower():
            continue
        result[item['index']] = {'device': item.get(device_key), 'name': props.get('application.name') or props.get('media.name') or f'#{item["index"]}'}
    return result


def switch(mode, device):
    """Set `device` as default and move every current stream to it."""
    _devices_kind, _streams_kind, _key, set_default, get_default, move = _kinds(mode)
    devices = _devices(mode)
    if device not in devices.values():
        raise RuntimeError(f'Audio device not found: {device}')
    target = next(index for index, name in devices.items() if name == device)
    previous_default = pactl(get_default).strip()
    pactl(set_default, device)
    original = {}
    attempted = set()
    for _pass in range(2):  # second pass: streams created during the first
        for index, stream in _streams(mode).items():
            if index in attempted:
                continue
            attempted.add(index)
            original[index] = {'device': devices.get(stream['device']), 'name': stream['name']}
            if stream['device'] == target:
                continue
            try:
                pactl(move, index, device)
            except RuntimeError:
                pass  # verified below: it may have ended, or the move was refused
    after = _streams(mode)
    moved, failed, gone = [], [], []
    for index, info in sorted(original.items()):
        if index not in after:
            gone.append({'index': index, 'name': info['name']})
        elif after[index]['device'] == target:
            moved.append({'index': index, 'name': info['name'], 'from': info['device']})
        else:
            failed.append({'index': index, 'name': info['name'], 'from': info['device']})
    default_now = pactl(get_default).strip()
    return {'mode': mode, 'default': default_now, 'requested': device, 'previous_default': previous_default,
            'default_ok': default_now == device, 'moved': moved, 'failed': failed, 'gone': gone}


def undo(result):
    """Restore the previous default and move back the streams that still exist."""
    mode = result['mode']
    _devices_kind, _streams_kind, _key, set_default, *_rest, move = _kinds(mode)
    restored, failed = [], []
    if result.get('previous_default'):
        pactl(set_default, result['previous_default'])
    current = _streams(mode)
    for stream in result.get('moved', []):
        if stream['index'] not in current or not stream.get('from'):
            continue
        try:
            pactl(move, stream['index'], stream['from'])
            restored.append(stream)
        except RuntimeError:
            failed.append(stream)
    return {'mode': mode, 'restored': restored, 'failed': failed}


def summary(result):
    if result['failed']:
        names = ', '.join(s['name'] for s in result['failed'][:4])
        return f'Device changed; {len(result["failed"])} stream(s) could not move: {names}'
    if not result['default_ok']:
        return 'The audio server kept another default device.'
    return 'Audio device changed' + (f'; {len(result["moved"])} stream(s) moved' if result['moved'] else '')


def main(argv):
    try:
        if len(argv) == 4 and argv[1] == 'switch':
            result = switch(argv[2], argv[3])
            print(json.dumps(dict(result, message=summary(result)), ensure_ascii=False))
            return 1 if result['failed'] or not result['default_ok'] else 0
        if len(argv) == 3 and argv[1] == 'undo':
            print(json.dumps(undo(json.loads(argv[2])), ensure_ascii=False))
            return 0
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(json.dumps({'error': str(error)}))
        return 1
    print(__doc__.strip().splitlines()[-3], file=sys.stderr)
    return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv))
