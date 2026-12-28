"""Exercise signed Core updates with two local builds, a temporary home and a loopback feed."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time

repo = Path(__file__).resolve().parents[1]
suffix = ".exe" if os.name == "nt" else ""
with tempfile.TemporaryDirectory(prefix="hm-up-", dir="/tmp" if sys.platform == "darwin" else None) as tmp:
    root = Path(tmp)
    home = root / "home"
    home.mkdir(mode=0o700)
    server = ThreadingHTTPServer(("127.0.0.1", 0), partial(SimpleHTTPRequestHandler, directory=tmp))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    keys = json.loads(subprocess.check_output(["node", "-e", """
        const {privateKey, publicKey} = require('node:crypto').generateKeyPairSync('ed25519')
        console.log(JSON.stringify({
          test_key: privateKey.export({type:'pkcs8',format:'pem'}),
          HELMR_UPDATE_PUBLIC_KEY: publicKey.export({type:'spki',format:'der'}).subarray(-32).toString('base64')
        }))
    """]))
    env = dict(os.environ, HELMR_HOME=str(home), HELMR_FAKE="1",
               HELMR_CORE_UPDATE_URL=f"http://127.0.0.1:{server.server_port}",
               HELMR_UPDATE_PUBLIC_KEY=keys["HELMR_UPDATE_PUBLIC_KEY"])
    env.pop("HELMR_CORE", None)
    env.pop("CARGO_TARGET_DIR", None)
    for name in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]:
        shutil.copy2(repo / name, root)
    shutil.copytree(repo / "crates", root / "crates")
    binaries = root / "target/debug"
    base = root / "installed"
    base.mkdir()
    cli = base / ("helmr" + suffix)
    daemon = base / ("helmr-core" + suffix)

    def build():
        subprocess.run(["cargo", "build", "--workspace", "--quiet"], cwd=root, env=env, check=True)

    def call(*args, fail=False):
        out = subprocess.run([cli, *args], env=env, capture_output=True, timeout=30)
        assert (out.returncode != 0) == fail, (args, out.stdout, out.stderr)
        return None if fail else json.loads(out.stdout)

    build()
    for binary in [cli, daemon]:
        shutil.copy2(binaries / binary.name, binary)
    info = json.loads(subprocess.check_output([daemon, "--release-info"]))
    old = info["version"]
    major, minor, patch = old.split(".")
    new = f"{major}.{minor}.{int(patch) + 1}"
    cargo = root / "Cargo.toml"
    cargo.write_text(cargo.read_text().replace(f'version = "{old}"', f'version = "{new}"'))
    build()
    target = info["platform"]
    for platform in ["linux-x86_64", "windows-x86_64", "macos-aarch64", "macos-x86_64"]:
        folder = root / "target/artifacts" / ("core-" + platform)
        folder.mkdir(parents=True)
        (folder / "info.json").write_text(json.dumps(dict(info, platform=platform, version=new)))
        shutil.copy2(binaries / daemon.name, folder / ("helmr-core.exe" if platform.startswith("windows") else "helmr-core"))
    subprocess.run(["node", repo / "scripts/package-release.mjs"], cwd=root, check=True,
                   env=dict(env, GITHUB_REF_NAME="v" + new))
    source = root / "target/core"
    (root / "target/publish").rename(source)
    feed = root / f"core/latest/core-{target}.json"
    payload = root / f"download/v{new}/helmr-core-{target}{suffix}"
    feed.parent.mkdir(parents=True)
    payload.parent.mkdir(parents=True)
    shutil.copy2(source / payload.name, payload)
    if len(sys.argv) == 2:
        # Paired desktop CI exercises the real signer with this run's throwaway key.
        signer = Path(sys.argv[1]).resolve(strict=True)
        subprocess.run(["node", signer], cwd=root, check=True,
                       env=dict(env, HELMR_UPDATE_SIGNING_KEY=keys["test_key"], CORE_TAG="v" + new))
        feed.write_bytes((root / "target/core-feeds" / feed.name).read_bytes())
    else:
        # Standalone Core CI needs neither the desktop checkout nor a release secret.
        index = json.loads((source / "core-release.json").read_text())
        content = json.dumps(dict(version=new, protocol=info["protocol"], **index["assets"][target]))
        signature = subprocess.check_output(["node", "-e", """
            const {sign} = require('node:crypto')
            console.log(sign(null, require('node:fs').readFileSync(0), process.env.TEST_KEY).toString('base64'))
        """], input=f"helmr-core-v1\n{target}\n{content}".encode(), env=dict(env, TEST_KEY=keys["test_key"]))
        feed.write_text(json.dumps(dict(feed=content, signature=signature.decode().strip())))
    original = feed.read_bytes()
    try:
        (home / "core-update-mode").write_text("off")
        assert call("version")["installed"] == old
        call("status", fail=True)
        started = call("daemon", "start")
        session = call("create", "fake", tmp)["id"]
        call("send", session, "/wait")
        feed.write_text(feed.read_text().replace(new, old))
        call("update", "--check", fail=True)
        feed.write_bytes(original)
        check = call("update", "--check")
        assert check["available"] == new and check["running"] == old, check
        payload.write_bytes(b"invalid")
        call("update", fail=True)
        assert call("status")["pid"] == started["pid"]
        shutil.copy2(source / payload.name, payload)
        updated = call("update")
        assert updated["running"] == new and updated["holder"] == old, updated
        assert call("status")["holder_pid"] == started["holder_pid"]
        assert call("resources")["agents"][0]["session"] == session
        assert call("sessions")["sessions"][0]["status"] == "working"
        assert call("update")["installed"] == new
        call("close", session)
        for _ in range(90):
            time.sleep(0.5)
            try:
                if call("status")["holder_version"] == new:
                    break
            except AssertionError:
                pass
        else:
            raise RuntimeError("idle holder did not upgrade")
        call("daemon", "stop-if-idle")
        time.sleep(1)
        assert call("daemon", "start")["version"] == new
        call("daemon", "stop-if-idle")
        time.sleep(1)
        print(f"Core {old} -> {new}, live session and idle holder handoff verified", flush=True)

        # A new home with no desktop. Notify must only cache the signed offer.
        home = root / "headless"
        home.mkdir(mode=0o700)
        env["HELMR_HOME"] = str(home)
        mode = home / "core-update-mode"
        mode.write_text("notify")
        subprocess.run([daemon, "update", "--auto"], env=env, check=True)
        offered = call("version")
        assert offered["available"] == new and offered["installed"] == old
        mode.write_text("auto")
        assert call("daemon", "start")["version"] == old
        for _ in range(60):
            time.sleep(0.5)
            if call("version")["running"] == new:
                break
        else:
            raise RuntimeError("background update did not activate")
        call("daemon", "stop-if-idle")
        time.sleep(1)
        active = next(home.glob("core-updates-*/active.json"))
        active.write_bytes(b"broken")
        assert call("daemon", "start")["version"] == old
        print("Notify, automatic background update and invalid cache fallback verified")
    finally:
        subprocess.run([cli, "daemon", "stop"], env=env, capture_output=True, timeout=10)
        server.shutdown()
