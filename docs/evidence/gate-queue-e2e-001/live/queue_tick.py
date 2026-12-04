import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time

binary = str(Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/fleetd").resolve())

with tempfile.TemporaryDirectory(prefix="fleetd-real-queue-") as temporary:
    root = Path(temporary)
    home = root / "home"
    fleet = home / ".fleetd"
    fleet.mkdir(parents=True)
    workspaces = home / "workspaces"
    workspaces.mkdir()
    tools = root / "bin"
    tools.mkdir()
    env = {
        "HOME": str(home),
        "PATH": f"{tools}:/usr/bin:/bin",
        "FLEETD_DB": str(root / "ledger.db"),
        "FLEETD_WORKSPACES": str(workspaces),
        "FLEETD_CHECK_OFFLINE": "1",
        "FLEETD_FLAGSHIP_SOCK": str(root / "flagship.sock"),
    }

    def run(*args, cwd=root):
        return subprocess.run(args, cwd=cwd, env=env, check=True, timeout=30,
                              text=True, capture_output=True).stdout

    (tools / "tmux").symlink_to("/usr/bin/false")
    agent = tools / "claude"
    agent.write_text("""#!/bin/sh
set -eu
case "${1:-}" in mcp) exit 0;; esac
cat > prompt.txt
touch rig-ok.txt
git add -A
git commit -qm 'rig work'
git push -q origin HEAD:main
printf '%s\\n' '{"type":"system","subtype":"init","session_id":"rig-queue"}' '{"type":"result","subtype":"success","session_id":"rig-queue"}'
""")
    agent.chmod(0o755)
    names = ["riggreen", "rigred", "riguser", "gated"]
    (fleet / "fleet.toml").write_text(
        '[[hosts]]\nname="rig-local"\nssh="local"\nmax_concurrent=4\n'
        f'workdir="{workspaces}"\nrepo={json.dumps(names)}\n')
    ids = {}
    for repo, spec in zip(names, (
        "verify: test -f rig-ok.txt",
        "verify: test -f never.txt",
        "acceptance: user-verify",
        "verify: test -f rig-ok.txt",
    )):
        checkout = workspaces / repo
        checkout.mkdir()
        run("git", "init", "-q", "-b", "main", cwd=checkout)
        run("git", "config", "user.name", "Fleetd Test", cwd=checkout)
        run("git", "config", "user.email", "rig@example.invalid", cwd=checkout)
        (checkout / "base.txt").write_text("baseline\n")
        run("git", "add", ".", cwd=checkout)
        run("git", "commit", "-qm", "baseline", cwd=checkout)
        remote = root / f"{repo}.git"
        run("git", "init", "-q", "--bare", "-b", "main", str(remote))
        run("git", "remote", "add", "origin", str(remote), cwd=checkout)
        run("git", "push", "-qu", "origin", "main", cwd=checkout)
        run(binary, "seat", "bootstrap", repo, str(workspaces), "--stream")
        brief = root / f"{repo}.md"
        brief.write_text(f"Test the real scheduler.\n{spec}\n")
        ids[repo] = re.search(r"QUEUED id=(\S+)", run(binary, "queue", "submit", str(brief), repo))[1]

    run(binary, "seat", "disable", "gated")
    with socket.socket() as socket_for_port:
        socket_for_port.bind(("127.0.0.1", 0))
        port = socket_for_port.getsockname()[1]
    log = root / "serve.log"
    with log.open("w") as output:
        serve = subprocess.Popen([binary, "serve", "--http", "--port", str(port),
                                  "--no-iroh", "--no-tmux-hooks"], env=env, cwd=root,
                                 stdout=output, stderr=subprocess.STDOUT)
        try:
            for _ in range(160):
                time.sleep(.15)
                with sqlite3.connect(root / "ledger.db") as db:
                    dispatches = dict(db.execute("SELECT seat,state FROM dispatches"))
                if dispatches == dict.fromkeys(names[:3], "review"):
                    break
                if serve.poll() is not None:
                    raise RuntimeError("serve exited")
            else:
                raise RuntimeError(f"unexpected dispatch states: {dispatches!r}")

            result = run(binary, "review", "auto")
            assert "1 passed, 1 failed, 1 skipped" in result, result
            with sqlite3.connect(root / "ledger.db") as db:
                rows = dict(db.execute("SELECT repo,status FROM task_queue"))
                assert rows == dict(zip(names, ("done", "delivered", "delivered", "queued"))), rows
                result_states = dict(db.execute("SELECT seat,state FROM dispatches"))
                assert result_states == {"riggreen": "done", "rigred": "review_failed", "riguser": "review"}, result_states
                note = db.execute("SELECT note FROM task_queue WHERE id=?", [ids["riggreen"]]).fetchone()[0]
                dispatch = db.execute("SELECT id FROM dispatches WHERE seat='riggreen'").fetchone()[0]
                assert note == f"gate pass (dispatch {dispatch})", note
            assert "[fleetd-job]" in (workspaces / "riggreen" / "prompt.txt").read_text()
            print(result.strip())
            print("Actual queue_tick drove green/red/user-verify; disabled seat stayed queued.")
        except Exception:
            print(log.read_text())
            raise
        finally:
            serve.terminate()
            serve.wait(timeout=8)
