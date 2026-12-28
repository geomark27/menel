"""Report the lifetime of a command in a dedicated MENEL session, without reading its output."""

import json
import os
import subprocess
import sys


def report(agent, state):
    cmd = [os.environ.get("MENEL_CLI", "menel-cli")]
    if host := os.environ.get("MENEL_REPORT_HOST"):
        cmd.extend(["--host", host])
    payload = json.dumps({"version": 1, "agent": agent, "state": state})
    subprocess.run([*cmd, "report"], input=payload.encode(), check=True, stdout=subprocess.DEVNULL)


def main():
    if len(sys.argv) < 3:
        sys.exit("usage: python run.py AGENT PROGRAM [ARG ...]")
    agent = sys.argv[1]
    report(agent, "working")
    try:
        code = subprocess.run(sys.argv[2:]).returncode
    except OSError as error:
        print(error, file=sys.stderr)
        code = 127
    except KeyboardInterrupt:
        code = 130
    try:
        report(agent, "done" if code == 0 else "failed")
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"could not report final state: {error}", file=sys.stderr)
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(main())
