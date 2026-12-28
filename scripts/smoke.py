"""Exercise packaged local IPC, CLI and idle-only shutdown without agent credentials."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

bin_dir = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug").resolve()
suffix = ".exe" if os.name == "nt" else ""
daemon = bin_dir / ("helmr-core" + suffix)
cli = bin_dir / ("helmr" + suffix)
assert daemon.is_file() and cli.is_file(), f"Incomplete Helmr installation: {bin_dir}"

with tempfile.TemporaryDirectory(prefix="hm-", dir="/tmp" if sys.platform == "darwin" else None) as root:
    env = dict(os.environ, HELMR_HOME=root, HELMR_FAKE="1")
    env.pop("HELMR_CORE", None)

    def run(*args, check=True):
        print(Path(args[0]).name, *args[1:3], flush=True)
        return subprocess.run(args, env=env, timeout=20, capture_output=True, check=check)

    def call(*args):
        return json.loads(run(cli, *args).stdout)

    try:
        assert b"helmr daemon" in run(cli, "--help").stdout
        assert run(cli, "status", check=False).returncode != 0
        assert run(cli, "--host", "test", "daemon", "stop", check=False).returncode != 0
        started = call("daemon", "start")
        assert call("status")["pid"] == started["pid"]
        assert call("daemon", "start")["pid"] == started["pid"]
        session = call("create", "fake", root)["id"]
        call("send", session, "/wait")
        restarted = call("daemon", "restart")
        assert restarted["holder_pid"] == started["holder_pid"] and restarted["pid"] != started["pid"]
        assert call("resources")["agents"][0]["session"] == session
        refused = run(cli, "daemon", "stop-if-idle", check=False)
        assert refused.returncode != 0 and "审批".encode() in refused.stderr, refused.stderr
        assert call("sessions")["sessions"][0]["status"] == "working"
        call("close", session)
        run(cli, "daemon", "stop-if-idle")
    finally:
        run(cli, "daemon", "stop", check=False)
        for _ in range(100):
            if not any((Path(root) / name).exists() for name in ["core.pipe", "core.sock"]):
                break
            time.sleep(0.05)
        else:
            raise RuntimeError("daemon did not shut down")
