"""Black-box tests against a temporary kernel. Python 3.9+ standard library."""
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from contextlib import ExitStack

ROOT = Path(__file__).resolve().parents[1]
BINARY = "umem-chunker-sidecar"
KERNEL = Path(os.environ["KERNEL_BIN"]).resolve()
APP = Path(os.environ.get("APP_BIN", ROOT / "target" / "release" / BINARY)).resolve()
TENANT = "test_" + os.urandom(6).hex()
TOKEN = os.urandom(32).hex()
STAMP = "2026-01-01T10:00:00Z"
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
checks = 0


def check(value, label):
    global checks
    if not value:
        raise AssertionError(label)
    checks += 1
    print(f"PASS {checks} {label}", flush=True)


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def request(host, path, data=None, tenant=None, expected=200):
    headers = {"Content-Type": "application/json"}
    if tenant:
        headers.update({"X-Tenant-ID": tenant, "X-UMEM-Internal-Token": TOKEN})
    body = None if data is None else json.dumps(data).encode()
    req = urllib.request.Request("http://" + host + path, body, headers)
    try:
        response = OPENER.open(req, timeout=15)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        if response.status != expected:
            raise RuntimeError(f"{path} expected {expected}, received {response.status}")
        return json.load(response)


def wait_for(process, predicate):
    for _ in range(120):
        if process.poll() is not None:
            raise RuntimeError(f"Child exited with code {process.returncode}")
        try:
            if predicate() and process.poll() is None:
                return
        except (urllib.error.URLError, ConnectionError):
            pass
        time.sleep(0.1)
    raise TimeoutError("Test fixture did not become ready")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def message(identity, text, **options):
    return dict(sessionId="test", timestamp=STAMP, type="user", sourceId=identity,
                content=text, idempotencyKey="key-" + identity, **options)


def verify():
    receipt = kernel("/verify")
    check(receipt["verified"] is True and receipt.get("verifyScope") == "full"
          and receipt["hashMismatches"] == 0, "Full kernel verification")


with ExitStack() as stack:
    root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "WINDIR") if k in os.environ}
    env.update(HOME=str(root), USERPROFILE=str(root), TMPDIR=str(root), TMP=str(root), TEMP=str(root))

    def launch(binary, **options):
        proc = subprocess.Popen([binary], cwd=root, env={**env, **options},
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        stack.callback(stop, proc)
        return proc

    host = address()
    engine = launch(KERNEL, UMEM_BASE_DIR=str(root / "store"), UMEM_HOST="127.0.0.1",
                    UMEM_PORT=host.split(":")[1])

    def kernel(path, data=None, tenant=TENANT):
        return request(host, path, data, tenant)

    wait_for(engine, lambda: kernel("/health").get("status") == "ok")
    kernel("/init", {})
    kernel("/session/start", {"sessionId": "test"})
    listener = address()
    config = dict(SIDECAR_TENANT=TENANT, SIDECAR_KERNEL_TOKEN=TOKEN,
                  SIDECAR_KERNEL_URL="http://" + host, SIDECAR_LISTEN=listener)

    def call(path, body=None, expected=200):
        return request(listener, path, body, expected=expected)

    tiers = {"tiny": 120, "small": 300, "medium": 600, "large": 1200}
    for overrides in ({"SIDECAR_TENANT": ""}, {"SIDECAR_CHUNK_TIERS": "off:100"},
                      {"SIDECAR_CHUNK_TIERS": "small:300,small:600"}, {"SIDECAR_CHUNK_TIERS": "tiny:79"}):
        child = launch(APP, **{**config, **overrides})
        check(child.wait(5) == 1, "Reject invalid configuration " + str(overrides))
    sidecar = launch(APP, **config, SIDECAR_CHUNK_TIERS="tiny:120,small:300,medium:600,large:1200",
                     SIDECAR_CHUNK_DEFAULT_TIER="small")
    wait_for(sidecar, lambda: call("/health")["tenant"] == TENANT)
    health = call("/health")
    check(sidecar.poll() is None and health["tenant"] == TENANT, "Our sidecar and tenant")
    check({t["name"]: t["chars"] for t in health["tiers"]} == tiers and
          health["version"] == "0.2.0" and health["defaultTier"] == "small"
          and health["minChunk"] == 40, "Health matches the configured tiers")
    text = "Precise retrieval across a small Markdown vault. " * 22

    def write(label, **options):
        return call("/message", message(label, text, **options))

    tiny = write("first", chunkTier="tiny")
    check(tiny["success"] and tiny["meta"]["chunkChars"] == 120 and tiny["chunks"] > 1, "Tiny write")
    hits = kernel("/recall?q=Precise+retrieval&limit=50")["messages"]
    check(hits and all(len(m["content"]) <= 160 for m in hits), "Tiny recall including merged remainder")
    check(write("second", chunkTier="large")["meta"]["chunkChars"] == 1200, "Large tier")
    check(write("third")["meta"]["tier"] == "small", "Default tier")
    check(write("override", chunkTier="tiny", chunkChars=750)["meta"]["chunkChars"] == 750, "Override wins")
    check(write("numeric", chunkChars=600)["meta"]["chunkChars"] == 600, "Numeric override")
    direct = message("identity", "  An exact copy.\r\n")
    del direct["idempotencyKey"]
    original = kernel("/message", direct)
    off = call("/message", dict(direct, chunkTier="off"))
    check(original["entryHash"] and original["entryHash"] == off["acks"][0]["entryHash"], "Same entry hash")
    check(off["acks"][0]["duplicate"], "Duplicate receipt")
    check(off["meta"]["mode"] == "off", "Bypass mode")

    def count():
        return kernel("/stats")["totalMessages"]

    before = count()
    write("long-off", chunkTier="off")
    check(count() == before + 1, "Long bypass is one write")
    check(write("alias", passthrough=True)["meta"]["mode"] == "off", "Passthrough alias")
    batch = [message(f"batch-{i}", text, **opt) for i, opt in enumerate(
        [{"chunkTier": "tiny"}, {"passthrough": True}, {"chunkTier": "medium"}, {}])]
    result = call("/message/batch", {"messages": batch})
    check(result["success"] and [p.get("tier", p["mode"]) for p in result["plan"]] ==
          ["tiny", "off", "medium", "small"], "Ordered mixed batch plan")

    def preview(value):
        return call("/chunk/preview", value)["previews"][0]

    check(len(preview(message("tail", text))["chunks"][-1]["content"]) >= 40, "Remainder merge")
    before = count()
    invalid = message("bad", "sample", chunkTier="unknown")
    err = call("/message", invalid, 400)
    check(err["error"] == "INVALID_CHUNK_TIER", "Reject unknown tier")
    check(err["knownTiers"] == list(tiers) + ["off"], "Known tiers returned")
    for option in ({"chunkChars": 79}, {"passthrough": "yes"}, {"passthrough": True, "chunkChars": 300}):
        check(call("/message", message("bad", "x", **option), 400)["error"], "Reject " + str(option))
    check(call("/message/batch", {"messages": [batch[0], invalid]}, 400)["error"], "Reject mixed invalid batch")
    check(count() == before, "No writes on invalid input")
    sample = preview(message("preview", text, chunkTier="tiny"))
    check(sample["meta"]["tier"] == "tiny" and count() == before, "Preview without writes")
    retry = write("first", chunkTier="tiny")
    check(count() == before and [a["entryHash"] for a in retry["acks"]] ==
          [a["entryHash"] for a in tiny["acks"]], "Safe replay with supplied keys")
    verify()
