#!/usr/bin/env python3
"""Small Rofi/Fuzzel control center. Commands use argument arrays, never shell input."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parent
HOME = Path.home()
ENV = dict(os.environ, LC_ALL='C', LANGUAGE='en')


def themed(name, template):
    """The current generation's themed file, else the read-only template."""
    generated = HOME / '.config/mango/local/current' / name
    return generated if generated.exists() else HOME / '.config/mango' / template


def run(args, timeout=15):
    result = subprocess.run(args, capture_output=True, text=True, env=ENV, timeout=timeout)
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or result.stdout.strip() or f'{args[0]} failed')
    return result.stdout.strip()


def choose(title, entries):
    if not entries:
        raise RuntimeError('No available items.')
    labels = [' '.join(label.splitlines()) for label, _ in entries]
    if os.environ.get('VICTORIA_MENU') == 'fuzzel' or not shutil.which('rofi'):
        args = ['fuzzel', '--dmenu', '--index', '--prompt', title + ': ', '--config', str(themed('fuzzel.ini', 'config/fuzzel.ini'))]
    else:
        args = ['rofi', '-dmenu', '-i', '-format', 'i', '-p', title, '-theme', str(themed('rofi-control-center.rasi', 'config/rofi/control-center.rasi'))]
    result = subprocess.run(args, input='\n'.join(labels), text=True, capture_output=True, env=ENV)
    if result.returncode or not result.stdout.strip().isdigit(): return None
    index = int(result.stdout.strip())
    return entries[index][1] if 0 <= index < len(entries) else None


def terminal(args):
    if not shutil.which('kitty'): raise RuntimeError('Install kitty for interactive authentication.')
    subprocess.Popen(['kitty', '--title', 'Victoria · Connection', '--hold', *args], start_new_session=True, env=ENV)


def nm_fields(line):
    fields, part, escaped = [], '', False
    for char in line:
        if escaped: part += char; escaped = False
        elif char == '\\': escaped = True
        elif char == ':': fields.append(part); part = ''
        else: part += char
    fields.append(part)
    return fields


def wifi():
    enabled = run(['nmcli', 'radio', 'wifi']) == 'enabled'
    action = choose('Wi-Fi', [('Turn Wi-Fi off' if enabled else 'Turn Wi-Fi on','toggle'), ('Connect to a network…','networks')])
    if action == 'toggle': run(['nmcli','radio','wifi','off' if enabled else 'on'])
    elif action == 'networks':
        rows=[]
        for line in run(['nmcli','-t','-f','BSSID,SSID,SIGNAL,SECURITY,DEVICE','device','wifi','list','--rescan','auto'],timeout=30).splitlines():
            parts=nm_fields(line)
            if len(parts)!=5:continue
            bssid,ssid,signal,security,device=parts
            if not re.fullmatch(r'(?:[0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}',bssid):continue
            rows.append((f'{ssid or "Hidden network"} · {signal}% · {security or "Open"}',(bssid,device,ssid)))
        selected=choose('Networks',rows)
        if selected:
            bssid,device,ssid=selected
            subprocess.run([sys.executable,str(ROOT/'wifi-connect.py'),bssid,device,ssid],env=ENV,check=True)


def bluetooth():
    enabled='Powered: yes' in run(['bluetoothctl','show'])
    entries=[('Turn Bluetooth off' if enabled else 'Turn Bluetooth on',('power',not enabled)),('Pair or manage devices…',('pair',None))]
    for line in run(['bluetoothctl','devices','Paired']).splitlines():
        match=re.match(r'Device ([0-9A-F:]{17}) (.*)',line,re.I)
        if match:entries.append((match[2],('device',match[1])))
    choice=choose('Bluetooth',entries)
    if not choice:return
    action,value=choice
    if action=='power':run(['bluetoothctl','power','on' if value else 'off'])
    elif action=='pair':
        if not shutil.which('blueman-manager'):raise RuntimeError('Install blueman to pair devices with authentication dialogs.')
        subprocess.Popen(['blueman-manager'],start_new_session=True)
    else:
        connected='Connected: yes' in run(['bluetoothctl','info',value])
        operation=choose('Device',[('Disconnect' if connected else 'Connect','disconnect' if connected else 'connect')])
        if operation:run(['bluetoothctl',operation,value],timeout=30)


def audio(kind):
    import audio_routing
    plural='sinks' if kind=='output' else 'sources'
    devices=json.loads(run(['pactl','--format=json','list',plural]))
    current=run(['pactl','get-default-sink' if kind=='output' else 'get-default-source'])
    entries=[]
    for item in devices:
        if kind=='input' and item['name'].endswith('.monitor'):continue
        entries.append((('● ' if item['name']==current else '')+item.get('description',item['name']),item['name']))
    selected=choose('Audio '+kind,entries)
    if selected:
        # Default device plus every stream already playing/recording, each one verified.
        result=audio_routing.switch('output' if kind=='output' else 'mic',selected)
        if result['failed']:
            raise RuntimeError(audio_routing.summary(result))


def power():
    if not shutil.which('powerprofilesctl'):
        raise RuntimeError('Power profiles need power-profiles-daemon and its service. This machine does not have it installed.')
    available=run(['powerprofilesctl','list'])
    current=run(['powerprofilesctl','get'])
    profiles=re.findall(r'^\s*\*?\s*(power-saver|balanced|performance):',available,re.M)
    chosen=choose('Hardware power profile',[(('● ' if p==current else '')+p,p) for p in profiles])
    if chosen:run(['powerprofilesctl','set',chosen])


def main():
    items=[('Wi-Fi',wifi),('Bluetooth',bluetooth),('Audio output',lambda:audio('output')),
           ('Microphone input',lambda:audio('input')),('Hardware power profile',power)]
    for title, action in [('Turn screens off','screen-off'),('Suspend','suspend')]:
        items.append((title,lambda a=action:run(['python3',str(ROOT/'session-controls.py'),a],timeout=60)))
    while True:
        selected=choose('Control center',items)
        if selected is None:return
        try:selected()
        except (RuntimeError,OSError,subprocess.SubprocessError,json.JSONDecodeError) as exc:
            choose('Could not complete',[(str(exc),None)])


if __name__=='__main__':
    # Prefer the Quickshell control center; this Rofi menu stays as the Waybar fallback.
    if '--gtk' not in sys.argv and shutil.which('quickshell'):
        try:
            if subprocess.run(
                    ['quickshell','ipc','-p',str(HOME/'.config/mango/quickshell'),'call','bar','controlCenter'],
                    capture_output=True,timeout=5).returncode==0:
                sys.exit(0)
        except (OSError,subprocess.TimeoutExpired):
            pass
    main()
