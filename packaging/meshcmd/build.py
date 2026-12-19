#!/usr/bin/env python3
"""Make meshcmd from the published files of MeshCentral and MeshAgent, as the MeshCentral server does it
(updateMeshCmd in meshcentral.js, exeHandler.js), and check that the result is the tested file.

usage: build.py x86_64|aarch64 OUT

The result is the agent program, then the scripts, their length (4 bytes, big endian) and a marker.
Everything comes from fixed versions, and the checksum of the result is fixed too, so nothing can change unnoticed."""
import hashlib, io, os, re, struct, sys, tarfile, time, urllib.request

VERSION = "1.2.5"      # MeshCentral
AGENT = "legacy-1.2.6"  # MeshAgent
# name of the agent file, its SHA-384 (agents/agent-defaults.json in MeshCentral), SHA-256 of the result (TESTED in src/meshcmd.rs)
ARCH = {
    "x86_64": ("meshagent_x86-64", "1bf04d9ced5c4be006d1ed714da04048d26e8f3ffdd02f39b69a73b6d73da98682dda7401ef33f04c621549aff6c3a28",
               "e2020878557cd6e6663c1681ac7d1bf7b424c946c664f966da6df2bd78551eed"),
    "aarch64": ("meshagent_aarch64", "56ad2fafbc15bac635c526c6f106dd0213c0b222265685f00cdd56ad8c3dfe7de6c4d8f52ea9ca183d50bc8d8c198477",
                "ae68c693ee1b3c133550bde8a9d2f7abd8a25ea50234a54a362b66e26cbef470"),
}
MARKER = bytes.fromhex("B996015880544A19B7F7E9BE44914C18")
ESCAPE = {"\\": "\\\\", '"': '\\"', "'": "\\'", "\b": "\\b", "\f": "\\f", "\n": "\\n", "\r": "\\r", "\t": "\\t"}

def get(url):
    for n in range(4):
        try: return urllib.request.urlopen(url, timeout=60).read()
        except OSError as e:
            if n == 3: sys.exit(f"{url}: {e}")
            time.sleep(3 * (n + 1))

def crlf(b):
    """The server's copy has Windows line ends, the one on GitHub has not."""
    return b.replace(b"\r\n", b"\n").replace(b"\n", b"\r\n").decode("latin-1")

def escape(t):
    """escapeCodeString in meshcentral.js. Characters outside of ASCII are dropped there too."""
    return "".join(ESCAPE.get(c, c) for c in t if c in ESCAPE or 32 <= ord(c) <= 127)

arch, out = sys.argv[1:]
name, agent_sum, result_sum = ARCH[arch]
agent = get(f"https://github.com/Ylianst/MeshAgent/releases/download/{AGENT}/{name}")
if hashlib.sha384(agent).hexdigest() != agent_sum: sys.exit(f"{name}: wrong checksum")
with tarfile.open(fileobj=io.BytesIO(get(f"https://github.com/Ylianst/MeshCentral/archive/refs/tags/{VERSION}.tar.gz"))) as t:
    top = f"MeshCentral-{VERSION}/agents/"
    modules = {m.name.rsplit("/", 1)[1][:-3]: t.extractfile(m).read() for m in t if re.fullmatch(re.escape(top) + r"modules_meshcmd/[^/]+\.js", m.name)}
    main = crlf(t.extractfile(top + "meshcmd.js").read())
js = "var addedModules = [];\r\n"
for n in sorted(modules, key=lambda n: n + ".js"): js += f'try {{ addModule("{n}", "{escape(crlf(modules[n]))}"); addedModules.push("{n}"); }} catch (ex) {{ }}\r\n'
js = (js + main.replace("'***Mesh*Cmd*Version***'", f"'{VERSION}'")).encode("utf-8")
data = agent + js + struct.pack(">I", len(js)) + MARKER
if hashlib.sha256(data).hexdigest() != result_sum: sys.exit("the result is not the tested file")
os.makedirs(os.path.dirname(os.path.abspath(out)), exist_ok=True)
with open(out, "wb") as f: f.write(data)
os.chmod(out, 0o755)
print(f"{out}: meshcmd {VERSION} for {arch}, {len(data)} bytes, checksum right")
