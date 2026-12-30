"""Generate disposable, phase-isolated drivers from the normal cross-language benches."""
from pathlib import Path
import subprocess
from os import environ

root = Path(__file__).resolve().parents[2]
out = root / "benches/target/profiles"
out.mkdir(parents=True, exist_ok=True)
sample = root / "benches/target/frozen/rust-1000000"

go = (root / "benches/cross.go").read_text()
go = go[:go.index("out := map[string]any")] + '''
    op := os.Args[2]
    f := func() { tc.ChunkText(a,cfg) }
    if op == "diff" { f = func() { diff() } }
    cpu := must(os.Create("go-"+op+".cpu"))
    if err := pprof.StartCPUProfile(cpu); err != nil { panic(err) }
    var before, after runtime.MemStats
    runtime.ReadMemStats(&before)
    times := measure(f)
    runtime.ReadMemStats(&after)
    pprof.StopCPUProfile()
    cpu.Close()
    runtime.GC()
    heap := must(os.Create("go-"+op+".heap"))
    if err := pprof.Lookup("allocs").WriteTo(heap,0); err != nil { panic(err) }
    heap.Close()
    json.NewEncoder(os.Stdout).Encode([]any{op,(after.TotalAlloc-before.TotalAlloc)/103,(after.Mallocs-before.Mallocs)/103,times})
}
'''
driver = out / "profile.go"
driver.write_text(go.replace('import (', 'import (\n "runtime"\n "runtime/pprof"'))
subprocess.run(["go", "build", "-o", out/"go-profile", driver],
               cwd=root/"adapters/go", env={**environ, "CGO_ENABLED":"0"}, check=True)
node = (root / "benches/cross.cjs").read_text().replace(
    "../crates/textcas-wasm/pkg/nodejs", "../../../crates/textcas-wasm/pkg/nodejs")
node = node[:node.index("console.log(JSON")] + """
const op = process.argv[3];
const func = op === 'diff' ? diff : () => tc.chunkText(a, cfg);
const session = new (require('node:inspector').Session)();
session.connect();
session.post('Profiler.enable');
session.post('Profiler.start');
const times = measure(func);
session.post('Profiler.stop', (err, data) => {
  if (err) throw err;
  fs.writeFileSync('node-'+op+'.cpuprofile', JSON.stringify(data.profile));
  console.log(JSON.stringify(times));
  session.disconnect();
});
"""
(out/"node.cjs").write_text(node)
for op in ("diff", "chunk"):
    for lang, cmd in (("go", ["./go-profile", sample, op]), ("node", ["node", "node.cjs", sample, op])):
        print(lang, op, flush=True)
        with (out/f"{lang}-{op}.json").open("w") as f:
            subprocess.run(cmd, cwd=out, check=True, stdout=f)
