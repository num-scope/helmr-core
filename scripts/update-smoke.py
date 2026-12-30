"""Exercise signed Core updates with two local builds, a temporary home and a loopback feed."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import hashlib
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
    # Keep debug assertions for loopback HTTP without compressing debug symbols four times.
    env = dict(os.environ, HELMR_HOME=str(home), HELMR_FAKE="1", CARGO_PROFILE_DEV_DEBUG="0",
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

    def sign(version, asset):
        content = json.dumps(dict(version=version, protocol=info["protocol"], **asset))
        signature = subprocess.check_output(["node", "-e", """
            const {sign} = require('node:crypto')
            console.log(sign(null, require('node:fs').readFileSync(0), process.env.TEST_KEY).toString('base64'))
        """], input=f"helmr-core-v1\n{target}\n{content}".encode(), env=dict(env, TEST_KEY=keys["test_key"]))
        return json.dumps(dict(feed=content, signature=signature.decode().strip()))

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
    index = json.loads((source / "core-release.json").read_text())
    asset = index["assets"][target]
    if len(sys.argv) == 2:
        # Paired desktop CI exercises the real signer with this run's throwaway key.
        signer = Path(sys.argv[1]).resolve(strict=True)
        subprocess.run(["node", signer], cwd=root, check=True,
                       env=dict(env, HELMR_UPDATE_SIGNING_KEY=keys["test_key"], CORE_TAG="v" + new))
        feed.write_bytes((root / "target/core-feeds" / feed.name).read_bytes())
    else:
        # Standalone Core CI needs neither the desktop checkout nor a release secret.
        feed.write_text(sign(new, asset))
    original = feed.read_bytes()
    # Serve only the archive for this update, then test a raw-only legacy feed.
    archive = payload.with_name(payload.name + ".xz")
    assert json.loads(json.loads(original)["feed"])["xz"] == asset["xz"]
    try:
        (home / "core-update-mode").write_text("off")
        initial = call("version")
        assert initial["installed"] == old and initial["checked_at"] is None
        call("status", fail=True)
        started = call("daemon", "start")
        session = call("create", "fake", tmp)["id"]
        call("send", session, "/wait")
        feed.write_text(feed.read_text().replace(new, old))
        call("update", "--check", fail=True)
        assert call("version")["checked_at"] is None
        feed.write_bytes(original)
        check = call("update", "--check")
        assert check["available"] == new and check["running"] == old, check
        assert check["checked_at"] and call("version")["checked_at"] == check["checked_at"]
        shutil.copy2(source / archive.name, archive)
        with archive.open("r+b") as f:
            f.write(b"invalid")
        call("update", fail=True)
        assert call("status")["pid"] == started["pid"]
        shutil.copy2(source / archive.name, archive)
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
        archive.unlink()
        shutil.copy2(source / payload.name, payload)
        feed.write_text(sign(new, dict(size=asset["size"], sha256=asset["sha256"])))
        home = root / "headless"
        home.mkdir(mode=0o700)
        env["HELMR_HOME"] = str(home)
        mode = home / "core-update-mode"
        mode.write_text("notify")
        subprocess.run([daemon, "update", "--auto"], env=env, check=True)
        offered = call("version")
        assert offered["available"] == new and offered["installed"] == old and offered["checked_at"]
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
        call("daemon", "stop-if-idle")
        time.sleep(1)

        # Replace only the desktop bundle. With checks off the old Core must survive.
        home = root / "desktop"
        home.mkdir(mode=0o700)
        env["HELMR_HOME"] = str(home)
        (home / "core-update-mode").write_text("off")
        pinned = root / f"core/v{old}" / feed.name
        pinned.parent.mkdir()
        pinned.write_bytes(original)
        preserve = [daemon, "update", "--preserve"]
        assert subprocess.run(preserve, env=env, capture_output=True).returncode != 0
        assert not list(home.glob("core-updates-*/active.json"))
        pinned.write_text(sign(old, dict(size=daemon.stat().st_size, sha256=hashlib.sha256(daemon.read_bytes()).hexdigest())))
        copy = root / f"download/v{old}" / payload.name
        copy.parent.mkdir()
        shutil.copy2(daemon, copy)
        if os.name != "nt":
            ssh = root / "fake-ssh"
            ssh.write_text("""#!/bin/sh
for arg do last="$arg"; done
echo "${last##* }" > "$HELMR_HOME/ssh-version"
echo "HELMR/1 missing x86_64-unknown-linux-musl"
""")
            ssh.chmod(0o700)
            env["HELMR_SSH"] = str(ssh)
        started = call("daemon", "start")
        assert started["desktop_independent"], started
        working = call("create", "fake", tmp)["id"]
        waiting = call("create", "fake", tmp)["id"]
        call("send", working, "/wait")
        call("send", waiting, "/approve")
        call("daemon", "stop-if-idle", fail=True)
        subprocess.run(preserve, env=env, check=True)
        # Remove the old installation, then reconnect using the new client's binaries.
        shutil.rmtree(base)
        cli = binaries / cli.name
        after = call("status")
        assert after["pid"] == started["pid"] and after["holder_pid"] == started["holder_pid"]
        states = {s["id"]: s["status"] for s in call("sessions")["sessions"]}
        assert states == {working: "working", waiting: "blocked"}, states
        if os.name != "nt":
            remote = binaries / "cores/x86_64-unknown-linux-musl/helmr-core"
            remote.parent.mkdir(parents=True)
            remote.touch()
            probe = subprocess.run([cli, "--host", "test", "sessions"], env=env, capture_output=True, timeout=15)
            assert b"requires installation" in probe.stderr, probe.stderr
            assert (home / "ssh-version").read_text().strip() == new
        call("close", waiting)
        call("close", working)
        retained = next(home.glob("core-updates-*/retained.json"))
        retained.rename(home / "saved")
        assert call("version")["installed"] == new
        (home / "saved").rename(retained)
        kept = call("version")
        assert kept["bundled"] == new and kept["installed"] == old and kept["checked_at"] is None
        assert call("daemon", "restart")["version"] == old
        assert call("update", "--check")["running"] == old
        assert call("update")["running"] == new
        print("Desktop-only upgrade, stale cache rejection and explicit Core update verified")
    finally:
        subprocess.run([cli, "daemon", "stop"], env=env, capture_output=True, timeout=10)
        server.shutdown()
