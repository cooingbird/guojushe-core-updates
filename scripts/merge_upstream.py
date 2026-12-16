#!/usr/bin/env python3
"""Three-way merge upstream core/ into own core/. Exit 0=no change, 10=merged, 1=conflict."""
import pathlib, re, shutil, subprocess, sys, filecmp, tempfile
root=pathlib.Path.cwd(); base=pathlib.Path(sys.argv[1]); theirs=pathlib.Path(sys.argv[2])
# base/theirs are upstream repo checkouts; merge core/ + root Cargo.toml.
# Cargo.lock is NOT merged: own lock is pruned to the core-only workspace
# while upstream's also covers hosts/*, so merging it conflicts on every
# upstream version bump. cargo build regenerates own lock in the workflow.
paths=set()
for d in [root,base,theirs]:
    for p in (d/'core').rglob('*'):
        if p.is_file(): paths.add(str(p.relative_to(d)))
    if (d/'Cargo.toml').exists(): paths.add('Cargo.toml')
conflicts=[]; changed=False
for rel in sorted(paths):
    o,b,t=root/rel,base/rel,theirs/rel
    if b.exists() and t.exists() and filecmp.cmp(b,t,shallow=False): continue
    changed=True
    if not t.exists():  # upstream deleted: delete only if own unchanged
        if o.exists() and b.exists() and filecmp.cmp(o,b,shallow=False): o.unlink()
        elif o.exists(): conflicts.append(rel+' (deleted upstream, modified own)')
        continue
    if not o.exists():
        o.parent.mkdir(parents=True,exist_ok=True); shutil.copy2(t,o); continue
    if b.exists() and filecmp.cmp(o,b,shallow=False):
        shutil.copy2(t,o); continue
    if not b.exists():
        if not filecmp.cmp(o,t,shallow=False): conflicts.append(rel+' (added both)')
        continue
    if rel=='core/Cargo.toml':
        # Own version is always ahead of upstream's, so the version line
        # conflicts on every upstream bump. Normalize it in all three sides,
        # merge the rest (dependencies etc.), then restore own version;
        # the workflow computes and writes the new version afterwards.
        own_ver=re.search(r'(?m)^version\s*=\s*"([\d.]+)"',o.read_text()).group(1)
        with tempfile.TemporaryDirectory() as td:
            sides=[]
            for i,src in enumerate([o,b,t]):
                txt=re.sub(r'(?m)^version\s*=\s*"[\d.]+"','version = "0.0.0"',src.read_text(),count=1)
                f=pathlib.Path(td,f'side{i}.toml'); f.write_text(txt); sides.append(f)
            r=subprocess.run(['git','merge-file','--diff3',str(sides[0]),str(sides[1]),str(sides[2])])
            merged=sides[0].read_text()
        o.write_text(re.sub(r'(?m)^version\s*=\s*"[\d.]+"',f'version = "{own_ver}"',merged,count=1))
        if r.returncode!=0: conflicts.append(rel)
        continue
    r=subprocess.run(['git','merge-file','--diff3',str(o),str(b),str(t)])
    if r.returncode!=0: conflicts.append(rel)
if conflicts:
    print('CONFLICTS:\n'+'\n'.join(conflicts)); sys.exit(1)
print('changed' if changed else 'no-change')
sys.exit(10 if changed else 0)
