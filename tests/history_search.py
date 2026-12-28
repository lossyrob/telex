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


def deliveries(detail):
    return sorted((d["message_id"], d["recipient"], d["consumed_at_ms"]) for d in detail["deliveries"])


def exercise(root, decision, other_store=None):
    env = clean_environment(root)
    subprocess.run([DEBUG / ("telex" + EXE), "init"], env=env, check=True, stdout=subprocess.DEVNULL)
    with closing(sqlite3.connect(env["TELEX_DB"])) as db:
        store = db.execute("SELECT logical_store_id FROM application_store_identity").fetchone()[0]
        checkpoint = subprocess.check_output(
            [EXAMPLE, "--backend", "default", "--store", store, "--checkpoint"], env=env, text=True
        ).strip()
        db.executemany(
            "INSERT INTO messages(id,thread_id,parent_id,to_addr,subject,body,sent_at_ms,created_at_ms) "
            "VALUES(?,1,?,'demo:b',?,?,1,1)",
            [(1, None, "Plan", ""), (2, 1, "Plan - violet", ""), (3, 1, "Alternative", ""),
             (4, 2, "Decision", decision), (5, 3, "Other", "violet")],
        )
        db.execute("UPDATE messages SET cc='demo:c,demo:d' WHERE id=4")
        db.executemany(
            "INSERT INTO deliveries(message_id,recipient,delivered_at_ms,consumed_at_ms) VALUES(?,?,1,?)",
            [(4, "demo:b", None), (4, "demo:c", 1), (4, "demo:d", 1), (5, "demo:b", 3)],
        )
        db.execute("INSERT INTO dispositions(message_id,recipient,state,note,at_ms) "
                   "VALUES(4,'demo:b','deferred','Review later',2),"
                   "(5,'demo:b','closed','Alternative dropped',3)")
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
        # Pass real stdout back through argv. Direct SQL inserts bypass the journal.
        cursor = json.loads(checkpoint)
        assert cursor["logical_store_id"] == store
        assert cursor["after_version"] == cursor["current_version"]
        changes = read("--changes", checkpoint, "--limit", "1")
        assert changes == {"changes": [], "next": cursor}
        assert read("--changes", json.dumps(changes["next"])) == changes
        read("--changes", json.dumps(changes), error=b"not a page")
        first = read("--subject", "violet", "--limit", "2")
        assert first == {"hits": [], "next_before": 4}
        second = read("--subject", "violet", "--limit", "2", "--before", str(first["next_before"]))
        hit, = second["hits"]
        assert hit["id"] == 2 and "body" not in hit
        selector = ("--thread", str(hit["thread_id"]))
        thread = read(*selector)
        rows = thread["messages"]
        assert [(m["id"], m["parent_id"]) for m in rows] == [(5, 3), (4, 2), (3, 1), (2, 1), (1, None)]
        assert all("body" not in m for m in rows)
        assert read("--thread", "4") == {"messages": [], "next_before": None}

        newest = read(*selector, "--limit", "3")
        assert newest == {"messages": rows[:3], "next_before": 3}
        sibling, reply, _ = newest["messages"]
        assert (sibling["latest_disposition"], reply["latest_disposition"]) == ("closed", "deferred")
        older = (*selector, "--limit", "3", "--before", str(newest["next_before"]))
        page = read(*older)
        assert page == {"messages": rows[3:], "next_before": None}
        assert page["messages"][0]["id"] == reply["parent_id"] == hit["id"]

        detail = read("--detail", str(reply["id"]))
        message = detail["message"]
        assert (message["id"], message["parent_id"], message["body"]) == (4, hit["id"], decision)
        assert (message["to_addr"], message["cc"]) == ("demo:b", "demo:c,demo:d")
        assert deliveries(detail) == [
            (4, "demo:b", None), (4, "demo:c", 1), (4, "demo:d", 1),
        ]
        disposition, = detail["dispositions"]
        assert (disposition["message_id"], disposition["recipient"]) == (4, "demo:b")
        assert (disposition["state"], disposition["note"]) == ("deferred", "Review later")
        closed = read("--detail", str(sibling["id"]))
        assert closed["message"]["id"] == 5 and closed["message"]["body"] == "violet"
        assert deliveries(closed) == [(5, "demo:b", 3)]
        closure, = closed["dispositions"]
        assert (closure["message_id"], closure["recipient"], closure["state"]) == (5, "demo:b", "closed")
        if other_store:
            read("--detail", "4", expected=other_store, error=b"store binding does not match")
        assert list(db.iterdump()) == before

        # Consumption alone does not change the primary's deferred disposition.
        db.execute("UPDATE deliveries SET consumed_at_ms=3 WHERE message_id=4 AND recipient='demo:b'")
        db.commit()
        before = list(db.iterdump())
        consumed = read("--detail", "4")
        assert consumed["message"] == message and consumed["dispositions"] == [disposition]
        assert deliveries(consumed) == [(4, "demo:b", 3), (4, "demo:c", 1), (4, "demo:d", 1)]
        assert list(db.iterdump()) == before

        db.execute("DELETE FROM messages WHERE id=2")
        db.commit()
        before = list(db.iterdump())
        assert read(*selector, "--limit", "3") == newest
        assert read(*older) == {"messages": rows[4:], "next_before": None}
        read("--detail", str(reply["parent_id"]), error=b"message not available")
        assert read("--detail", "4") == consumed
        assert list(db.iterdump()) == before
        return store, second, thread


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        a, hits, thread = exercise(root / "a", "Proceed\n\x1b[31mUntrusted text")
        b, other_hits, other_thread = exercise(root / "b", "Hold\n\x1b[31mUntrusted text", a)
        assert a != b and hits == other_hits and thread == other_thread
