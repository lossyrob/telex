"""Run the opt-in history-search example against disposable SQLite stores."""

from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile

from release_candidate import clean_environment


DEBUG = Path(__file__).resolve().parents[1] / "target" / "debug"
EXE = ".exe" if os.name == "nt" else ""
EXAMPLE = DEBUG / "examples" / ("history-search" + EXE)


def exercise(root, decision, other_store=None):
    env = clean_environment(root)
    subprocess.run([DEBUG / ("telex" + EXE), "init"], env=env, check=True, stdout=subprocess.DEVNULL)
    with closing(sqlite3.connect(env["TELEX_DB"])) as db:
        store = db.execute("SELECT logical_store_id FROM application_store_identity").fetchone()[0]
        db.executemany(
            "INSERT INTO messages(id,thread_id,parent_id,to_addr,subject,body,sent_at_ms,created_at_ms) "
            "VALUES(?,1,?,'demo:b',?,?,1,1)",
            [(1, None, "Plan", ""), (2, 1, "Plan - violet", ""), (3, 1, "Alternative", ""),
             (4, 2, "Decision", decision), (5, 3, "Other", "violet")],
        )
        db.execute("UPDATE messages SET cc='demo:c,demo:d' WHERE id=4")
        db.executemany(
            "INSERT INTO deliveries(message_id,recipient,delivered_at_ms,consumed_at_ms) VALUES(4,?,1,?)",
            [("demo:b", None), ("demo:c", 1), ("demo:d", 1)],
        )
        db.execute("INSERT INTO dispositions(message_id,recipient,state,note,at_ms) "
                   "VALUES(4,'demo:b','deferred','Review later',2)")
        db.commit()

        def read(*args, expected=store, error=None):
            cmd = [EXAMPLE, "--backend", "default", "--store", expected, *args]
            result = subprocess.run(cmd, env=env, capture_output=True)
            if error:
                assert result.returncode and not result.stdout and error in result.stderr, result
                return
            result.check_returncode()
            assert b"\x1b" not in result.stdout
            page = json.loads(result.stdout)
            assert page.pop("logical_store_id") == store
            return page

        before = list(db.iterdump())
        first = read("--subject", "violet", "--limit", "2")
        assert first == {"hits": [], "next_before": 4}
        second = read("--subject", "violet", "--limit", "2", "--before", str(first["next_before"]))
        hit, = second["hits"]
        assert hit["id"] == 2 and "body" not in hit
        thread = read("--thread", str(hit["thread_id"]))
        rows = thread["messages"]
        assert [(m["id"], m["parent_id"]) for m in rows] == [(5, 3), (4, 2), (3, 1), (2, 1), (1, None)]
        assert all("body" not in m for m in rows)
        assert read("--thread", "4") == {"messages": [], "next_before": None}
        reply, = [m for m in rows if m["parent_id"] == hit["id"]]
        detail = read("--detail", str(reply["id"]))
        assert detail["message"]["id"] == 4 and detail["message"]["body"] == decision
        assert {d["recipient"]: d["consumed_at_ms"] for d in detail["deliveries"]} == {
            "demo:b": None, "demo:c": 1, "demo:d": 1,
        }
        disposition, = detail["dispositions"]
        assert (disposition["state"], disposition["note"]) == ("deferred", "Review later")
        if other_store:
            read("--detail", "4", expected=other_store, error=b"store binding does not match")
        assert list(db.iterdump()) == before

        db.execute("DELETE FROM messages WHERE id=2")
        db.commit()
        before = list(db.iterdump())
        read("--detail", "2", error=b"message not available")
        assert read("--detail", "4") == detail
        assert list(db.iterdump()) == before
        return store, second, thread


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        a, hits, thread = exercise(root / "a", "Proceed\n\x1b[31mUntrusted text")
        b, other_hits, other_thread = exercise(root / "b", "Hold\n\x1b[31mUntrusted text", a)
        assert a != b and hits == other_hits and thread == other_thread
