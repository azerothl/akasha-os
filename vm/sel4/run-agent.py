#!/usr/bin/env python3
"""Boot a prebuilt Akasha seL4 guest. Host sends keystrokes, never computes a guest task."""
import argparse
import hashlib
from pathlib import Path
from queue import Empty, Queue
import subprocess
import sys
import threading
import time


def exercise(process, negative, cycles):
    stream = Queue()

    def read_serial():
        while True:
            chunk = process.stdout.read(1)
            stream.put(chunk)
            if not chunk:
                break

    threading.Thread(target=read_serial, daemon=True).start()

    def expect(command, *required, echo=True):
        if command is not None:
            if sys.platform == "win32":
                # QEMU's Windows stdio backend can lose a burst of input or
                # buffer a final CR. Emulate keystrokes, including Enter.
                for octet in command.encode("ascii") + b"\r\n":
                    process.stdin.write(bytes([octet]))
                    process.stdin.flush()
                    time.sleep(0.01)
            else:
                process.stdin.write(command.encode("ascii") + b"\r")
                process.stdin.flush()
        data = bytearray()
        deadline = time.monotonic() + 15
        while not data.endswith(b"aos> "):
            try:
                chunk = stream.get(timeout=max(0, deadline - time.monotonic()))
            except Empty:
                raise RuntimeError(f"No prompt after {command!r}: {data[-200:]!r}") from None
            if not chunk or len(data) > 32768 or time.monotonic() > deadline:
                raise RuntimeError(f"Broken guest console: {data[-200:]!r}")
            data.extend(chunk)
        reply = data.decode("ascii").replace("\r", "")
        if echo:
            print(reply[:-5], end="", flush=True)
        lines = reply.splitlines()
        for fragment in required:
            if not any(line.startswith(fragment) for line in lines):
                raise RuntimeError(f"Missing {fragment!r} in {reply!r}")
        if process.poll() is not None:
            raise RuntimeError("The VM exited unexpectedly.")

    expect(None, "Akasha OS | seL4")
    expect("status", "JOB 0 idle")
    expect("report", "EMPTY:")
    if negative:
        expect("goal 31:30", "FAILED: result verification failed.")
        expect("status", "JOB 1 failed")
        expect("approve 1", "STALE:")
        expect("report", "EMPTY:")
        print("PASS: incorrect proposal rejected, no report")
        return

    for bad in ["goal -1:2", "goal 12:3x", "goal 1000000:0", "goal 1:",
                "goal " + "1:2 " * 9, "goal " + "1" * 140 + ":1"]:
        expect(bad, "INVALID:")
    expect("status", "JOB 0 idle")
    expect("goal 120:90 50:60 30:30", "PLAN:", "JOB 1 awaiting-approval",
           "rows=3 expected=200 received=180 net=-20", "Review rows: 1 2")
    expect("goal 1:1", "BUSY:")
    expect("auto 1", "DENIED:")
    expect("approve 2", "STALE:")
    expect("report", "EMPTY:")
    expect("approve 1", "JOB 1 committed")
    expect("approve 1", "STALE:")
    expect("goal 2:1 5:6", "JOB 2 awaiting-approval",
           "rows=2 expected=7 received=7 net=0", "Review rows: 1 2")
    expect("decline 2", "JOB 2 declined")
    expect("report", "REPORT 1 committed", "rows=3 expected=200 received=180 net=-20")
    expect("goal " + " ".join(["999999:999999"] * 8),
           "rows=8 expected=7999992 received=7999992 net=0", "All rows match.")
    expect("decline 3", "JOB 3 declined")
    for number in range(4, 4 + cycles):
        expect("goal 3:4", f"JOB {number} awaiting-approval",
               "rows=1 expected=3 received=4 net=1", echo=False)
        expect(f"decline {number}", f"JOB {number} declined", echo=False)
    if cycles:
        print(f"PASS: {cycles} more goal/decline cycles; per-cycle logs omitted")
    last = 4 + cycles
    expect("goal 100:80", f"JOB {last} awaiting-approval")
    expect("revoke", "REVOKED:")
    expect(f"approve {last}", "DENIED:")
    expect("status", f"JOB {last} awaiting-approval")
    expect("report", "REPORT 1 committed", "rows=3 expected=200 received=180 net=-20")
    expect("audit", "AUDIT:", f"{last} write-revoked", f"{last} access-denied")
    print("PASS: seL4 agent, human approval, revocation and report retention")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path)
    parser.add_argument("--smoke", action="store_true", help="Run deterministic serial tests")
    parser.add_argument("--cycles", type=int, default=0, help="Extra goal cycles in smoke mode")
    parser.add_argument("--negative-control", action="store_true",
                        help="Test the separately built wrong-total image")
    args = parser.parse_args()
    if args.cycles < 0 or (args.cycles and (not args.smoke or args.negative_control)):
        parser.error("--cycles requires the regular smoke test and a nonnegative count.")
    here = Path(__file__).resolve().parent
    kind = "agent-fault" if args.negative_control else "agent"
    image = args.image or here / "build" / kind / "loader.img"
    if not image.is_file():
        parser.error(f"{image} missing. Build it or use --image.")
    print("SHA256:", hashlib.sha256(image.read_bytes()).hexdigest(), flush=True)
    command = [
        "qemu-system-aarch64", "-machine", "virt,virtualization=on", "-cpu", "cortex-a53",
        "-m", "2G", "-nic", "none", "-display", "none", "-monitor", "none", "-serial", "stdio",
        "-device", "loader,file=" + image.name.replace(",", ",,") + ",addr=0x70000000,cpu-num=0",
    ]
    if not (args.smoke or args.negative_control):
        print("Ctrl+C to quit. This VM uses RAM only.", flush=True)
        try:
            return subprocess.call(command, cwd=image.parent)
        except KeyboardInterrupt:
            return 0
    with subprocess.Popen(command, cwd=image.parent, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT) as process:
        try:
            exercise(process, args.negative_control, args.cycles)
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
    return 0


if __name__ == "__main__":
    sys.exit(main())
