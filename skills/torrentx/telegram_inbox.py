"""Persistent queue for Telegram requests that can invoke Antigravity."""
from contextlib import closing, contextmanager
from dataclasses import dataclass
import json
import os
import time

QUEUE_TTL = 20 * 60
HISTORY_TTL = 86400
PER_ACCOUNT_LIMIT = 4
BRIDGE_LIMIT = 32


class InboxInUse(RuntimeError):
    pass


@dataclass(frozen=True)
class Reply:
    request: int
    user: int
    message: int
    parts: list[str]
    outcome: str


class Inbox:
    def __init__(self, cursor):
        self.cursor = cursor
        with closing(cursor.open()) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS agent_inbox (
                id INTEGER PRIMARY KEY, user INTEGER NOT NULL, message INTEGER NOT NULL,
                text TEXT, received INTEGER NOT NULL, state TEXT NOT NULL
            )""")
            db.execute("CREATE INDEX IF NOT EXISTS inbox_state ON agent_inbox(state,id)")
            db.execute("CREATE INDEX IF NOT EXISTS inbox_user ON agent_inbox(user,id)")
            db.execute("""CREATE TABLE IF NOT EXISTS agent_replies (
                request INTEGER PRIMARY KEY REFERENCES agent_inbox(id) ON DELETE CASCADE,
                parts TEXT NOT NULL, outcome TEXT NOT NULL, due_at REAL NOT NULL,
                in_flight INTEGER NOT NULL DEFAULT 0
            )""")

    @contextmanager
    def listen_lock(self):
        # One poller and one agent worker may own this database at a time, including across processes.
        path = self.cursor.path.with_suffix(self.cursor.path.suffix + ".listener.lock")
        with path.open("a+b") as stream:
            stream.seek(0)
            try:
                if os.name == "nt":
                    import msvcrt
                    msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                raise InboxInUse("A Telegram bridge is already using this inbox") from None
            yield
        # Closing the handle releases the operating system lock even on an interrupted exit.

    def expire(self, db, now):
        db.execute("UPDATE agent_inbox SET state='expired',text=NULL WHERE state='queued' AND received<=?",
                   (now - QUEUE_TTL,))
        db.execute("DELETE FROM agent_inbox WHERE received<=? AND state NOT IN ('running','queued')",
                   (now - HISTORY_TTL,))

    def recover(self):
        with closing(self.cursor.open()) as db, db:
            db.execute("UPDATE agent_inbox SET state='uncertain',text=NULL WHERE state='running'")
            db.execute("UPDATE agent_inbox SET state='reply_unconfirmed' WHERE id IN "
                       "(SELECT request FROM agent_replies WHERE in_flight=1)")
            db.execute("DELETE FROM agent_replies WHERE in_flight=1")
            self.expire(db, int(time.time()))

    def enqueue(self, update_id, user, message, text):
        now = int(time.time())
        with closing(self.cursor.open()) as db, db:
            # Move the Telegram offset and preserve the request together.
            if not self.cursor.claim_in(db, update_id, now):
                return "duplicate"
            self.expire(db, now)
            active, account = db.execute(
                "SELECT count(*),coalesce(sum(user=?),0) FROM agent_inbox "
                "WHERE state IN ('queued','running','reply_pending')",
                (user,)).fetchone()
            if active >= BRIDGE_LIMIT or account >= PER_ACCOUNT_LIMIT:
                return "full"
            db.execute("INSERT INTO agent_inbox (user,message,text,received,state) VALUES (?,?,?,?, 'queued')",
                       (user, message, text, now))
        return "queued"

    def take(self, allowed):
        with closing(self.cursor.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT id,user,message,text,received FROM agent_inbox WHERE state='queued' "
                             "ORDER BY id LIMIT 1").fetchone()
            if row is None:
                return None
            request, user, message, text, received = row
            if user not in allowed or received <= int(time.time()) - QUEUE_TTL:
                db.execute("UPDATE agent_inbox SET state=?,text=NULL WHERE id=?",
                           ("expired" if user in allowed else "cancelled", request))
                return ()
            db.execute("UPDATE agent_inbox SET state='running',text=NULL WHERE id=?", (request,))
            if text.strip() == "/new":
                db.execute("DELETE FROM sessions WHERE user_id=?", (user,))
            return request, user, message, text

    def queue_reply(self, request, parts, outcome):
        with closing(self.cursor.open()) as db, db:
            updated = db.execute("UPDATE agent_inbox SET state='reply_pending' "
                                 "WHERE id=? AND state='running'", (request,)).rowcount
            if updated != 1:
                raise RuntimeError("Agent inbox lost its active request")
            db.execute("INSERT INTO agent_replies (request,parts,outcome,due_at) VALUES (?,?,?,?)",
                       (request, json.dumps(parts), outcome, time.time()))

    def take_reply(self, allowed):
        with closing(self.cursor.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            while True:
                # A deferred reply blocks later answers only in the same chat.
                row = db.execute(
                    "SELECT r.request,i.user,i.message,r.parts,r.outcome,r.due_at,i.received "
                    "FROM agent_replies r JOIN agent_inbox i ON i.id=r.request "
                    "WHERE r.in_flight=0 AND NOT EXISTS (SELECT 1 FROM agent_inbox earlier "
                    "WHERE earlier.user=i.user AND earlier.state='reply_pending' AND earlier.id<i.id) "
                    "ORDER BY r.due_at,r.request LIMIT 1").fetchone()
                if row is None:
                    return None, None
                request, user, message, parts, outcome, due, received = row
                now = time.time()
                expires = received + HISTORY_TTL
                if user not in allowed or expires <= now:
                    self.finish_reply(db, request, "reply_failed")
                    continue
                if due > now:
                    return None, min(due, expires) - now
                db.execute("UPDATE agent_replies SET in_flight=1 WHERE request=?", (request,))
                return Reply(request, user, message, json.loads(parts), outcome), None

    def retry_reply(self, reply, delay):
        with closing(self.cursor.open()) as db, db:
            db.execute("UPDATE agent_replies SET in_flight=0,due_at=? WHERE request=?",
                       (time.time() + delay, reply.request))

    def reply_delivered(self, reply):
        with closing(self.cursor.open()) as db, db:
            if len(reply.parts) == 1:
                self.finish_reply(db, reply.request, reply.outcome)
            else:
                db.execute("UPDATE agent_replies SET parts=?,in_flight=0 WHERE request=?",
                           (json.dumps(reply.parts[1:]), reply.request))

    def reply_failed(self, reply, state):
        with closing(self.cursor.open()) as db, db:
            self.finish_reply(db, reply.request, state)

    @staticmethod
    def finish_reply(db, request, state):
        db.execute("UPDATE agent_inbox SET state=? WHERE id=? AND state='reply_pending'", (state, request))
        db.execute("DELETE FROM agent_replies WHERE request=?", (request,))

    def status(self, user):
        now = int(time.time())
        with closing(self.cursor.open()) as db:
            queued, running, replies = db.execute(
                "SELECT coalesce(sum(state='queued' AND received>?),0),coalesce(sum(state='running'),0),"
                "coalesce(sum(state='reply_pending'),0) "
                "FROM agent_inbox WHERE user=?", (now - QUEUE_TTL, user)).fetchone()
            last = db.execute("SELECT CASE WHEN state='queued' THEN 'expired' ELSE state END "
                              "FROM agent_inbox WHERE user=? AND state NOT IN ('running','reply_pending') "
                              "AND (state!='queued' OR received<=?) AND received>? ORDER BY id DESC LIMIT 1",
                              (user, now - QUEUE_TTL, now - HISTORY_TTL)).fetchone()
            return queued, running, last[0] if last else None, replies

    def cancel_latest(self, user):
        now = int(time.time())
        with closing(self.cursor.open()) as db, db:
            return db.execute("UPDATE agent_inbox SET state='cancelled',text=NULL WHERE id=("
                              "SELECT id FROM agent_inbox WHERE user=? AND state='queued' AND received>? "
                              "ORDER BY id DESC LIMIT 1)", (user, now - QUEUE_TTL)).rowcount == 1
