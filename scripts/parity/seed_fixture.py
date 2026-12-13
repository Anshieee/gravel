#!/usr/bin/env python3
"""Seed our transcript fixture's message stamps from one clock.

Both sides of a parity pair must show the same two stamps: the user message
from yesterday at 17:33 *local*, the assistant reply from *now*.  Deriving
them at seed time is what stops a capture taken tomorrow from reading
"yesterday at ..." on both footers, which looks exactly like a formatter bug.

usage: seed_fixture.py [db] [--print]
"""
import sqlite3
import sys
import time

USER_HOUR, USER_MIN = 17, 33


def stamps(now=None):
    """(user_epoch, assistant_epoch) for a seed taken at `now` (default: now)."""
    now = time.time() if now is None else now
    y = time.localtime(now - 86400)
    user = time.mktime((y.tm_year, y.tm_mon, y.tm_mday, USER_HOUR, USER_MIN, 0, 0, 0, -1))
    return int(user), int(now)


def main(argv):
    path = "/tmp/popdata/workbench.sqlite"
    show = "--print" in argv
    for a in argv[1:]:
        if not a.startswith("--"):
            path = a
    user_ts, now_ts = stamps()
    db = sqlite3.connect(path)
    for mid, role in db.execute("select id, role from messages order by id").fetchall():
        ts = user_ts if role == "user" else now_ts
        db.execute("update messages set created_at=? where id=?", (ts, mid))
        if show:
            print("messages.id", mid, role, ts, time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(ts)))
    db.commit()
    if show:
        print("seeded", path, "user", user_ts, "assistant", now_ts)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
