from __future__ import annotations

import argparse
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO))

from PySide6.QtCore import QCoreApplication
from app.rs_bridge.ipc import DaemonIpcClient


def main() -> int:
    parser = argparse.ArgumentParser(description="Smoke-test IPC v2 connection against a running Rust daemon.")
    parser.add_argument("--pipe", required=True, help="Named Pipe path")
    parser.add_argument("--timeout", type=float, default=10.0, help="Connection timeout seconds")
    args = parser.parse_args()

    app = QCoreApplication(sys.argv)
    client = DaemonIpcClient(args.pipe)
    client.start()
    try:
        deadline = time.monotonic() + args.timeout
        while not client.isConnected and time.monotonic() < deadline:
            app.processEvents()
            time.sleep(0.05)
        if not client.isConnected:
            raise RuntimeError(f"Failed to connect to daemon pipe {args.pipe}")

        fut = client.request("GetState")
        req_deadline = time.monotonic() + 5.0
        while not fut.done() and time.monotonic() < req_deadline:
            app.processEvents()
            time.sleep(0.05)
        reply = fut.result(timeout=1.0)
        if reply.get("type") != "State":
            raise RuntimeError(f"Unexpected GetState reply: {reply}")
        data = reply.get("data") or {}
        print(
            f"Packaged daemon GetState OK: appVersion={data.get('appVersion')} "
            f"githubSites={len(data.get('githubSites') or [])}"
        )
        return 0
    finally:
        client.stop()


if __name__ == "__main__":
    raise SystemExit(main())
