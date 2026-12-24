"""The lock of a file as a computing worker holds it, for the checks of the job runner."""
import os
from pathlib import Path


def hold(lock: Path):
    """Take a lock of the job runner, such as `queue.lock` of a jobs folder: a run then waits for its turn."""
    f = open(lock, "a+b")
    if os.name == "nt":
        import msvcrt
        f.seek(0)
        msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    return f


def release(f) -> None:
    if os.name == "nt":
        import msvcrt
        f.seek(0)
        msvcrt.locking(f.fileno(), msvcrt.LK_UNLCK, 1)
    f.close()
