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
cli = bin_dir / ("helmrctl" + suffix)

with tempfile.TemporaryDirectory(prefix="hm-", dir="/tmp" if sys.platform == "darwin" else None) as root:
    env = dict(os.environ, HELMR_HOME=root, HELMR_CORE=str(daemon), HELMR_FAKE="1")

    def run(*args, check=True):
        print(Path(args[0]).name, args[1], flush=True)
        return subprocess.run(args, env=env, timeout=20, capture_output=True, check=check)

    def call(*args):
        return json.loads(run(cli, *args).stdout)

    try:
        session = call("create", "fake", root)["id"]
        call("send", session, "/wait")
        refused = run(daemon, "stop-if-idle", check=False)
        assert refused.returncode != 0 and "审批".encode() in refused.stderr, refused.stderr
        assert call("sessions")["sessions"][0]["status"] == "working"
        call("close", session)
        run(daemon, "stop-if-idle")
    finally:
        run(daemon, "stop", check=False)
        for _ in range(100):
            if not any((Path(root) / name).exists() for name in ["core.pipe", "core.sock"]):
                break
            time.sleep(0.05)
        else:
            raise RuntimeError("daemon did not shut down")
