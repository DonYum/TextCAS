import collections
import json
import math
from pathlib import Path
import re
import statistics

folder = Path(__file__).resolve().parents[1] / 'target/profiles'

def read(file):
    return json.loads((folder/file).read_text())

def attributed(op, mode):
    data = read(op+'.'+mode)
    stacks = collections.Counter()
    for p in data['pps']:
        frames = [data['ftbl'][i] for i in p['fs']]
        if any('measured_operation' in f for f in frames):
            name = next((f for f in frames if 'textcas_' in f or 'ZSTD' in f),frames[0])
            stacks[name.split(' (in ')[0].split(': ',1)[-1]] += p['tb']
    print('stack bytes',sum(stacks.values()),[(k[:88],v) for k,v in stacks.most_common(4)])
    return [sum(p[k] for p in data['pps']) for k in ('tb','tbk')]

for op in ('open','draft','diff','save'):
    for mode in ('heap','copy'):
        actual = attributed(op, mode)
        setup = [sum(p[k] for p in read('idle.'+mode)['pps']) for k in ('tb','tbk')]
        print(op,mode,[x-y for x,y in zip(actual,setup)])
    for codec in ('raw','zstd'):
        values = [x/1e6 for line in (folder/f'{op}-{codec}.wall').read_text().splitlines() for x in json.loads(line)]
        print(op,codec,len(values),round(statistics.median(values),2))
for op in ('diff','chunk'):
    h = collections.Counter()
    for n in read('node-'+op+'.cpuprofile')['nodes']:
        frame = n['callFrame']
        name = frame['functionName']
        key = ('bridge' if name=='wasm-to-js' or name.startswith('module.exports.__') else
               'wasm' if frame['url'].startswith('wasm:') else 'others')
        h[key] += n.get('hitCount',0)
    print('node',op,h,statistics.median(read('node-'+op+'.json'))/1e6)
    go = read('go-'+op+'.json')
    print('go',go[:3],statistics.median(go[3])/1e6)
for op in ('mixed','race'):
    result = read('pg-'+op+'.json')
    print(op,result['elapsed'])
    for k in ('writes','conflicts','reads','gc'):
        v=sorted(result[k])
        if v:
            print(k,len(v),statistics.median(v)/1e6,v[math.ceil(.95*len(v))-1]/1e6)
waits=collections.defaultdict(list)
for line in (folder/'pg.log').read_text().splitlines():
    m=re.search(r'acquired (\S+) on (\w+).*after ([\d.]+) ms',line)
    if m:
        waits[m[1],m[2]].append(float(m[3]))
for k,v in waits.items():
    print(k,len(v),round(sum(v),2),statistics.median(v))
for op in ('open', 'draft', 'diff', 'save'):
    data = read(op + '.heap')
    contexts = [p for p in data['pps']
                if any('measured_operation' in data['ftbl'][i] for i in p['fs'])
                and any('ZSTD_createDCtx' in data['ftbl'][i] for i in p['fs'])]
    print(op, 'ZSTD_createDCtx count/bytes', sum(p['tbk'] for p in contexts),
          sum(p['tb'] for p in contexts))
    print(op, 'sampled CPU', next((line for line in (folder/(op+'.cpu.txt')).read_text().splitlines()
                                  if 'sha256_block' in line), 'see CPU profile'))
