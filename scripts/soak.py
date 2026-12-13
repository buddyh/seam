"""Run two isolated test peers for eight hours. Requires Python 3.10+, SSH and Cargo."""
import argparse
import asyncio
from pathlib import Path
import shlex
import subprocess
import tempfile

TEST = "loopback::soak::peer"
# Run in a fresh directory on each host, from exactly the same committed inputs.
# Build before exchanging pins. The test process inherits the remaining stdin.
WORKER = """
import os, subprocess, sys, tempfile
with tempfile.TemporaryDirectory(prefix="seam-soak-") as root:
    os.chdir(root)
    subprocess.run(["tar", "-xf", "-"], input=sys.stdin.buffer.read(int(sys.argv[1])), check=True)
    os.environ["SEAM_CONFIG_DIR"] = os.path.join(root, "config")
    os.environ["CARGO_TARGET_DIR"] = os.path.join(root, "target")
    os.environ["SEAM_SOAK_SECONDS"] = sys.argv[2]
    os.environ.pop("SEAM_SOAK_LISTEN", None)
    if sys.argv[3] == "remote":
        os.environ["SEAM_SOAK_LISTEN"] = os.environ["SSH_CONNECTION"].split()[2]
    cmd = ["cargo", "test", "--locked", "--release", "--bin", "seam", "-j", "2",
           sys.argv[4], "--", "--exact", "--ignored", "--nocapture"]
    sys.exit(subprocess.call(cmd))
"""


async def send(peer: asyncio.subprocess.Process, data: bytes) -> None:
    """Send archive or handshake bytes to an isolated test."""
    peer.stdin.write(data)
    await peer.stdin.drain()


async def run(host: str, seconds: int, output: Path) -> None:
    """Pin both generated identities over SSH and collect progress and RSS."""
    repo = Path(__file__).resolve().parents[1]
    rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo).strip().decode()
    archive = subprocess.check_output(
        ["git", "archive", rev, "Cargo.toml", "Cargo.lock", "src", "tests"], cwd=repo
    )
    (output / "revision").write_text(rev + "\n")
    peers = {}

    async def launch(side: str) -> asyncio.subprocess.Process:
        cmd = ["python3", "-c", WORKER, str(len(archive)), str(seconds), side, TEST]
        if side == "remote":
            cmd = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=20",
                   "--", host, shlex.join(cmd)]
        with (output / f"{side}.stderr").open("wb") as errors:
            peer = await asyncio.create_subprocess_exec(
                *cmd, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=errors
            )
        peers[side] = peer
        await send(peer, archive)
        return peer

    async def receive(side: str, marker: bytes = b"") -> bytes:
        peer = peers[side]
        rss = []
        with (output / f"{side}.log").open("ab") as log:
            while line := await peer.stdout.readline():
                if marker and line.startswith(marker):
                    return line[len(marker):]
                log.write(line)
                log.flush()
                if line.startswith(b"SAMPLE "):
                    rss.append(int(line.split()[2]))
                    print(side, line.decode().strip(), flush=True)
        if await peer.wait() or marker or len(rss) < 2:
            raise RuntimeError(f"{side} failed or returned incomplete samples. Check {output}")
        print(f"{side} RSS KiB start={rss[0]} end={rss[-1]} peak={max(rss)}")
        return b""

    try:
        local, remote = await asyncio.gather(launch("local"), launch("remote"))
        pins = await asyncio.gather(receive("local", b"PIN "), receive("remote", b"PIN "))
        await send(remote, pins[0])
        await send(local, pins[1])
        await send(local, await receive("remote", b"BOUND "))
        await asyncio.wait_for(asyncio.gather(receive("local"), receive("remote")), seconds + 90)
        for path in output.glob("*.stderr"):
            with path.open(errors="replace") as log:
                if any("error:" in line.lower() or "panicked at" in line for line in log):
                    raise RuntimeError(f"Errors in {path}")
    finally:
        for peer in peers.values():
            peer.stdin.close()
            if peer.returncode is None:
                peer.terminate()
                await peer.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", help="SSH alias of the Linux test host, reachable over IPv4 UDP")
    parser.add_argument("--seconds", type=int, default=8 * 3600)
    args = parser.parse_args()
    if not 3 <= args.seconds <= 86400:
        parser.error("duration must be between 3 and 86400 seconds")
    logs = Path(tempfile.mkdtemp(prefix="seam-soak-logs-", dir=Path.home()))
    print(f"Logs in {logs}", flush=True)
    asyncio.run(asyncio.wait_for(run(args.host, args.seconds, logs), args.seconds + 1200))
