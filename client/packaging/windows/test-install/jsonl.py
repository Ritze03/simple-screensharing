# Reads the script's -Progress json output on stdin; prints one compact line per event and fails on a line that is not
# valid JSON, a missing "sss"/"ev" key, or a non-ASCII byte (the stream must survive any console code page).
import json, sys
raw = sys.stdin.buffer.read()
if any(b > 127 for b in raw):
    print("NON-ASCII BYTE IN OUTPUT"); sys.exit(1)
n = 0
for line in raw.decode().splitlines():
    if not line.strip():
        continue
    try:
        o = json.loads(line)
    except ValueError:
        print("NOT JSON:", line); sys.exit(1)
    assert o.get("sss") == 1 and "ev" in o, line
    n += 1
    ev = o.pop("ev"); o.pop("sss")
    if ev == "log" and len(sys.argv) < 2:
        continue                      # logs are noisy; steps, errors, status and done are what the tests check
    print("  ", ev, json.dumps(o, sort_keys=True)[:230])
print("   (%d events, all valid)" % n)
