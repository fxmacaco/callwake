# Errors come and go in the big Scala project: does every correction show? scalaloop.py scala <rounds>
import os,sys,tempfile,time
here=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,here)
rounds=int(sys.argv.pop()); sys.argv=[sys.argv[0]]
commands={"__name__":"commands","__file__":os.path.join(here,"commands.py")}
exec(open(os.path.join(here,"commands.py"),encoding="utf-8").read().split("\nok = [")[0],commands)
t=commands["Tester"]("scala"); m=t.m; wire=os.path.join(tempfile.gettempdir(),"callwake-wire.txt"); shown=0
def tail(since):
    global shown
    shown+=1
    if not os.path.exists(wire) or shown>3: return
    for l in open(wire,encoding="utf-8",errors="replace"):
        if l[:13].isdigit() and int(l[:13])>=since: print("     ",l.rstrip()[7:300])
f35=m["features"][35]; text=t.read(f35); money=t.read(m["money"]); other=m["features"][36]
old,new,message,files=m["signature"]; before={p:t.read(p) for p in t.sources() if p!=m["money"]}
bad=0
def clean(what,since):
    global bad
    r=t.cw("check",f35); wrong=(r["total_count"] or 0)>0
    print(f"{what}: {'STALE' if wrong else r['status']} {r.ms} ms",flush=True)
    if wrong:
        bad+=1
        for wait in (0,1,4,8):
            time.sleep(wait); again=t.cw("check",f35); print(f"   after {wait} s more: {again['total_count']} {again['status']} {again.ms} ms",flush=True)
        tail(since)
t.cw("check",".")
for i in range(rounds):
    since=int(time.time()*1000)
    wrong=f'object Wrong{i} {{ val a: Int = "x" }}' if i%2==0 else f'object Wrong{i} {{ val a: Int = (1 }}'
    t.write(f35,text+f'\n{wrong}\n'); r=t.cw("check",f35); print(f"{i} broken: {r['total_count']} {r['status']} {r.ms} ms")
    t.cw("check","."); t.cw("check",m["money"]); t.write(f35,text); clean(f"{i} corrected",since)
    since=int(time.time()*1000)
    for p,x in before.items(): t.write(p,x+f"// {i}\n")
    t.write(m["money"],money.replace(old,new,1)); r=t.cw("check",f35); print(f"{i} all files and the callee: {r['total_count']} {r['status']} {r.ms} ms")
    for p,x in before.items(): t.write(p,x)
    t.write(m["money"],money); clean(f"{i} all back",since)
print("stale answers:",bad); sys.exit(1 if bad else 0)
