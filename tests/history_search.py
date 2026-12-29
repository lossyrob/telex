"""Run the opt-in history-search example against disposable SQLite stores."""

from contextlib import closing
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
from types import SimpleNamespace

from release_candidate import CANDIDATE_PROTOCOL_MINOR, Proof, clean_environment, create_fixture_root


DEBUG = Path(__file__).resolve().parents[1] / "target" / "debug"
EXE = ".exe" if os.name == "nt" else ""
CLI = DEBUG / ("telex" + EXE)
EXAMPLE = DEBUG / "examples" / ("history-search" + EXE)


def thread_page(read, cursor, thread_id, limit):
    page = read("--changes", json.dumps(cursor), "--evidence", "--limit", str(limit))
    assert page["next"]["logical_store_id"] == cursor["logical_store_id"]
    current = {}
    events = []
    for event in page["changes"]:
        message_id = event["message_id"]
        if message_id not in current:
            summary = read("--summary", str(message_id))["summary"]
            assert summary["id"] == message_id and "body" not in summary
            current[message_id] = summary
        if current[message_id]["thread_id"] == thread_id:
            events.append(event)
    members = {i: row for i, row in current.items() if row["thread_id"] == thread_id}
    return events, members, page["next"]


def replay(root):
    proof = Proof(SimpleNamespace(postgres_url=None), root,
                  {"commands": [], "daemons": [], "cleanup": []})
    env, _ = proof.environment("journal")
    proof.telex(CLI, env, "init")
    store = proof.sql(env, None, "SELECT logical_store_id FROM application_store_identity")

    def read(*args):
        result = subprocess.check_output([EXAMPLE, "--backend", "default", "--store", store, *args],
                                         env=env, stderr=subprocess.PIPE, timeout=45)
        assert b"private body" not in result
        page = json.loads(result)
        assert page["logical_store_id"] == store
        return page

    def write(address, *args):
        receipt = proof.telex(CLI, env, "--address", address, *args, "--session", address)
        return json.loads(receipt.stdout)

    def send(subject):
        return write("demo:a", "send", "--to", "demo:b", "--subject", subject, "--body", "private body")

    try:
        proof.start_daemon(CLI, env, CANDIDATE_PROTOCOL_MINOR)
        for address in ("demo:a", "demo:b"):
            write(address, "attach")
        cursor = read("--checkpoint")
        plan = send("Plan")
        thread_id = plan["thread_id"]
        first, second = [write("demo:b", "reply", "--to-message", plan["id"],
                               "--subject", subject, "--body", "private body")["id"]
                         for subject in ("First", "Second")]
        checkpoint = read("--checkpoint")
        original = read("--thread", str(thread_id))["messages"]
        assert [row["id"] for row in original] == [second, first, plan["id"]]

        unrelated = send("Unrelated")["id"]
        write("demo:a", "defer", "--id", first)
        write("demo:a", "handle", "--id", second)
        noise = send("Another thread")["id"]
        child = write("demo:a", "reply", "--to-message", first, "--body", "private body")["id"]
        write("demo:a", "handle", "--id", first)
        neighbor = send("Neighbor")["id"]
    finally:
        proof.cleanup()

    with closing(sqlite3.connect(env["TELEX_DB"])) as db:
        before = list(db.iterdump())
        for message_id, subject in [(plan["id"], "Plan"), (first, "First"), (second, "Second")]:
            page = read("--changes", json.dumps(cursor), "--limit", "1")
            assert page["next"]["logical_store_id"] == store
            assert page["changes"] == [{"kind": "message", "message_id": message_id}]
            result = read("--summary", str(page["changes"][0]["message_id"]))
            assert (result["summary"]["id"], result["summary"]["subject"]) == (message_id, subject)
            assert "body" not in result["summary"]
            cursor = page["next"]
        assert cursor["after_version"] == checkpoint["after_version"]

        lookups = []

        def tracked_read(*args):
            if args[0] == "--summary":
                lookups.append(int(args[1]))
            return read(*args)

        events, current, cursor = thread_page(tracked_read, checkpoint, thread_id, 1)
        assert not events and not current and lookups == [unrelated]
        assert checkpoint["after_version"] < cursor["after_version"] < cursor["current_version"]
        saved = cursor.copy()

        def interrupted_read(*args):
            if args == ("--summary", str(second)):
                raise subprocess.TimeoutExpired(args, 45)
            return read(*args)

        try:
            events, current, cursor = thread_page(interrupted_read, cursor, thread_id, 10)
        except subprocess.TimeoutExpired:
            assert cursor == saved and not events and not current
        else:
            raise AssertionError("expected a transient summary failure")

        lookups.clear()
        events, current, cursor = thread_page(tracked_read, cursor, thread_id, 10)
        assert lookups == [first, second, noise, child, neighbor]
        assert set(current) == {first, second, child}
        assert all(current[i]["parent_id"] == plan["id"] and
                   current[i]["latest_disposition"] == "handled" for i in (first, second))
        assert current[child]["parent_id"] == first
        versions = [e["version"] for e in events]
        assert versions == sorted(set(versions))
        assert [(e["message_id"], e["kind"], e["recipient"], e.get("state")) for e in events] == [
            (first, "disposition", "demo:a", "deferred"),
            (second, "consumption", "demo:a", None),
            (second, "disposition", "demo:a", "handled"),
            (child, "message", "demo:b", None),
            (first, "consumption", "demo:a", None),
            (first, "disposition", "demo:a", "handled"),
        ]
        assert read("--changes", json.dumps(cursor)) == {
            "logical_store_id": store, "changes": [], "next": cursor,
        }
        assert list(db.iterdump()) == before

        # Replay the saved page after losing a current row, not its journal entry.
        db.execute("DELETE FROM messages WHERE id=?", (child,))
        db.commit()
        before = list(db.iterdump())
        cursor = saved.copy()
        try:
            events, current, cursor = thread_page(read, cursor, thread_id, 10)
        except subprocess.CalledProcessError as error:
            assert error.cmd[-2:] == ["--summary", str(child)]
            assert not error.output and b"message not available" in error.stderr
            assert cursor == saved
        else:
            raise AssertionError("missing child resolved to a neighbor")
        journal = read("--changes", json.dumps(cursor), "--evidence", "--limit", "10")
        missing, = [e for e in journal["changes"] if e["message_id"] == child]
        gap = (journal["logical_store_id"], missing["version"], missing["message_id"])
        assert gap == (store, versions[3], child)
        assert read("--summary", str(neighbor))["summary"]["id"] == neighbor
        # Abandon the incomplete browse; checkpoint before rebuilding current membership.
        fresh = read("--checkpoint")
        rebuilt = read("--thread", str(thread_id))["messages"]
        assert [row["id"] for row in rebuilt] == [second, first, plan["id"]]
        assert thread_page(read, fresh, thread_id, 10) == ([], {}, fresh)
        assert list(db.iterdump()) == before


def deliveries(detail):
    return sorted((d["message_id"], d["recipient"], d["consumed_at_ms"]) for d in detail["deliveries"])


def exercise(root, decision, other_store=None):
    env = clean_environment(root)
    subprocess.run([CLI, "init"], env=env, check=True, stdout=subprocess.DEVNULL)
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

        for row in (rows[-1], reply, sibling):
            assert read("--summary", str(row["id"])) == {"summary": row}
        read("--summary", "6", error=b"message not available")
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
            read("--summary", "4", expected=other_store, error=b"store binding does not match")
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
        read("--summary", str(reply["parent_id"]), error=b"message not available")
        read("--detail", str(reply["parent_id"]), error=b"message not available")
        assert read("--detail", "4") == consumed
        assert list(db.iterdump()) == before

        # A detail read would fail decoding this body. Summary must not fetch it.
        maximum = 2**63 - 1
        db.execute("INSERT INTO messages(id,to_addr,subject,body,sent_at_ms,created_at_ms) "
                   "VALUES(?,'demo:b','Boundary',X'FF',1,1)", (maximum,))
        db.commit()
        before = list(db.iterdump())
        read("--summary", str(maximum - 1), error=b"message not available")
        boundary = read("--summary", str(maximum))["summary"]
        assert boundary["id"] == maximum and boundary["subject"] == "Boundary" and "body" not in boundary
        assert list(db.iterdump()) == before
        return store, second, thread


if __name__ == "__main__":
    root = create_fixture_root()
    try:
        replay(root)
        a, hits, thread = exercise(root / "a", "Proceed\n\x1b[31mUntrusted text")
        b, other_hits, other_thread = exercise(root / "b", "Hold\n\x1b[31mUntrusted text", a)
        assert a != b and hits == other_hits and thread == other_thread
    finally:
        shutil.rmtree(root)
