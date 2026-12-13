# CPython's standard library at work (json, hashlib, re, decimal, sorting),
# deterministic; prints what it computed. (The WASI build has no zlib.)
import decimal
import hashlib
import json
import re
import sys

text = open(sys.argv[1], "rb").read()
words = re.findall(rb"[a-z]{4,}", text)
counts = {}
for w in words:
    counts[w] = counts.get(w, 0) + 1
top = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))[:5]
print("python", sys.version.split()[0], "words", len(words), "distinct", len(counts))
print("top", [(w.decode(), c) for w, c in top])
print("sha256", hashlib.sha256(text).hexdigest())
rows = [{"id": i, "v": (i * 7919) % 10007, "s": str(i) * 3} for i in range(20000)]
blob = json.dumps(rows, sort_keys=True)
back = json.loads(blob)
print("json", len(blob), sum(r["v"] for r in back))
decimal.getcontext().prec = 60
print("decimal", decimal.Decimal(1) / decimal.Decimal(7), decimal.Decimal(2).sqrt())
primes = [n for n in range(2, 60000) if all(n % p for p in range(2, int(n**0.5) + 1))]
print("primes", len(primes), primes[-1])
