#!/usr/bin/env python3
"""uc-discord on a stand-in for Discord's REST API and gateway, on this
machine only: run by `make check`.
usage: discord.py <port> <uc-discord built with -DAPI and -DGATEWAY on 127.0.0.1:port>...
(one built with memory checks, one without: the checks themselves wake up)"""
import base64
import hashlib
import json
import os
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time

sent, live, asked = [], [], []


class Discord(socketserver.StreamRequestHandler):
    def handle(self):
        while line := self.rfile.readline().decode():
            method, path, _ = line.split()
            head = {}
            while (h := self.rfile.readline().decode().strip()):
                key, _, value = h.partition(":")
                head[key.lower()] = value.strip()
            if head.get("upgrade", "").lower() == "websocket":
                return self.gateway(head["sec-websocket-key"])
            body = self.rfile.read(int(head.get("content-length", 0)))
            if head.get("content-type", "").startswith("multipart/form-data"):
                # a file with its message: "payload_json", then "files[0]"
                assert b'name="files[0]"; filename=' in body, body
                body = body.split(b"\r\n\r\n")[1].split(b"\r\n")[0]
            self.answer(method, path, json.loads(body or b"null"))

    def answer(self, method, path, body):
        reply = {"id": "1", "username": "me", "global_name": "Me"}
        if method == "POST" and path.endswith("/messages"):
            # the first of several takes longest
            time.sleep(0.4 if body["content"] == "text 0" else 0)
            sent.append(body["content"])
            reply = {"id": str(1000 + len(sent)), "channel_id": "5", "content": body["content"], "author": {"id": "1", "username": "me"}}
        elif "/messages/search?" in path:
            asked.append(path)
            found = {"id": "8", "channel_id": path.split("/")[2] if "/channels/" in path else "21", "content": "cats & dogs", "author": {"id": "2", "username": "ann"}}
            reply = {"total_results": 1, "messages": [[found]] if "content=" in path else []}
        elif path == "/users/@me/channels":
            reply = {"id": "6", "type": 1, "recipients": [{"id": body["recipient_id"], "username": "bob"}]}
        elif "/messages?" in path:
            asked.append(path)
            reply = [{"id": "11", "channel_id": "5", "content": "old", "author": {"id": "2", "username": "ann"}}]
        data = json.dumps(reply).encode()
        self.wfile.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n" % len(data) + data)

    def say(self, text):
        data = text.encode()
        size = bytes([len(data)]) if len(data) < 126 else b"\x7e" + struct.pack(">H", len(data)) if len(data) < 65536 else b"\x7f" + struct.pack(">Q", len(data))
        self.wfile.write(b"\x81" + size + data)

    def gateway(self, key):
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        self.wfile.write(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n".encode())
        self.say(json.dumps({"op": 10, "d": {"heartbeat_interval": 41250}}))
        live.append(self)
        while self.rfile.read(1):
            pass


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def event(name, d):
    live[-1].say(json.dumps({"op": 0, "s": 1, "t": name, "d": d}))


def until(what, seconds=10):
    end = time.time() + seconds
    while not what():
        assert time.time() < end, "timed out"
        time.sleep(0.02)


def check(helper, idle):
    sent.clear()
    live.clear()
    with tempfile.TemporaryDirectory() as d:
        env = {"PATH": "/usr/bin:/bin", "HOME": d, "ASAN_OPTIONS": "hard_rss_limit_mb=4000:detect_leaks=0"}
        log = open(d + "/log", "w+")
        p = subprocess.Popen([helper, d], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, env=env)
        got = []
        threading.Thread(target=lambda: got.extend(json.loads(line) for line in p.stdout), daemon=True).start()

        def ask(**c):
            p.stdin.write(json.dumps(c).encode() + b"\n")
            p.stdin.flush()

        got_ev = lambda name: [e for e in list(got) if e["ev"] == name]
        ask(cmd="token", value="x")
        until(lambda: live)
        # nonsense from the gateway: none of it may end the helper
        for junk in ("", "{", "[]", "null", '{"op":0}', '{"op":0,"t":"NOPE","d":7}'):
            live[-1].say(junk)
        for name in ("READY", "GUILD_CREATE", "CHANNEL_CREATE", "MESSAGE_CREATE", "MESSAGE_UPDATE", "MESSAGE_DELETE", "MESSAGE_ACK", "TYPING_START",
                     "PRESENCE_UPDATE", "VOICE_STATE_UPDATE", "THREAD_LIST_SYNC", "MESSAGE_REACTION_ADD", "GUILD_MEMBERS_CHUNK", "CALL_CREATE", "CALL_DELETE"):
            for shape in (None, 7, [], {}, {"id": 7, "channel_id": None, "guild_id": [], "user": "x"}):
                event(name, shape)
        friend = {"id": "2", "username": "ann"}
        server = {"id": "20", "name": "Pets", "roles": [], "channels": [{"id": "21", "type": 0, "name": "talk", "last_message_id": "7"}]}
        event("READY", {"session_id": "s", "user": {"id": "1", "username": "me"}, "users": [friend, {"id": "3", "username": "bob_99", "global_name": "Bob"}, {"id": "4", "username": "bob the stranger"}], "relationships": [{"id": "3", "type": 1}],
                        "private_channels": [{"id": "5", "type": 1, "recipients": [friend], "last_message_id": "9"}], "guilds": [server]})
        until(lambda: any(e["id"] == "5" for e in got_ev("chat")))
        event("MESSAGE_CREATE", {"id": "10", "channel_id": "5", "content": "ж" * 200000, "author": friend})
        until(lambda: any(len(e["text"]) == 200000 for e in got_ev("message")))
        # several texts at once arrive as written
        for i in range(8):
            ask(cmd="send", chat="5", text=f"text {i}")
        until(lambda: len(sent) == 8)
        assert sent == [f"text {i}" for i in range(8)], sent
        # answers say which command they are for
        ask(cmd="history", chat="5", limit=1, id="3:a")
        until(lambda: any(e.get("for") == "3:a" for e in got_ev("history_done")))
        assert [e["id"] for e in got_ev("message") if e.get("for") == "3:a"] == ["11"]
        # people by their names, a chat made with one, messages in every place
        ask(cmd="find", query="ob", id="3:f")
        ask(cmd="find", query="@AN", id="3:g")
        until(lambda: len(got_ev("find_done")) == 2)
        found = sorted((e["for"], e["title"], e["sub"], e.get("chat"), e.get("user")) for e in got_ev("found"))
        assert found == [("3:f", "Bob", "@bob_99 · friend", None, "3"), ("3:g", "ann", "@ann", "5", None)], found
        ask(cmd="open_person", user="3", id="3:o")
        until(lambda: got_ev("opened"))
        assert got_ev("opened")[0]["chat"] == "6" and any(e["id"] == "6" for e in got_ev("chat"))
        asked.clear()
        ask(cmd="find", query="cats & dogs", more=True, id="3:h")
        until(lambda: len(got_ev("find_done")) == 3)
        found = sorted((e["chat"], e["chat_title"], e["in"]) for e in got_ev("message") if e.get("for") == "3:h")
        assert found == [("21", "#talk · Pets", "messages"), ("5", "ann", "messages")], (found, asked)
        assert len(asked) == 4 and all("=cats%20%26%20dogs" in a for a in asked), asked
        asked.clear()
        ask(cmd="history", chat="5", around="9", id="3:n")
        ask(cmd="history", chat="5", after="9", id="3:n")
        until(lambda: len(asked) == 2)
        assert sorted(a.split("&")[1] for a in asked) == ["after=9", "around=9"], asked
        ask(cmd="send", chat="5", text="with an id", id="3:b")
        until(lambda: got_ev("sent"))
        done = got_ev("sent")[0]
        assert done["for"] == "3:b" and any(e["id"] == done["message"] and e["mine"] and "for" not in e for e in got_ev("message")), done
        ask(cmd="send_file", chat="5", path="/nowhere/at/all", id="3:c")
        until(lambda: any(e.get("for") == "3:c" for e in got_ev("error")))
        ask(cmd="send_file", chat="5", path=__file__, caption="a file", id="3:d")
        until(lambda: any(e["for"] == "3:d" for e in got_ev("sent")))
        assert sent[-2:] == ["with an id", "a file"], sent
        # which new messages notify, by the user's settings
        num = [5000]

        def notes(channel, author="2", **more):
            num[0] += 1
            mid = str(num[0])
            event("MESSAGE_CREATE", {"id": mid, "channel_id": channel, "content": "x", "type": 0, "author": {"id": author, "username": "u"}, **more})
            until(lambda: any(e["id"] == mid for e in got_ev("message")))
            return "notify" in next(e for e in got_ev("message") if e["id"] == mid)

        me = {"mentions": [{"id": "1", "username": "me"}]}
        settings = lambda guild, **s: event("USER_GUILD_SETTINGS_UPDATE", {"guild_id": guild, "message_notifications": 3, "muted": False, "channel_overrides": [], **s})
        assert notes("5") and notes("21") and not notes("5", author="1") and not notes("5", flags=1 << 12) and not notes("5", type=3) and not notes("21", type=7)
        settings("20", message_notifications=1)
        assert not notes("21") and notes("21", **me) and notes("21", mention_everyone=True)
        settings("20", message_notifications=0, muted=True, suppress_everyone=True)
        assert not notes("21") and notes("21", **me) and not notes("21", mention_everyone=True)
        settings("20", channel_overrides=[{"channel_id": "21", "muted": True, "message_notifications": 2}])
        assert not notes("21", **me)
        settings("20")  # a channel not named any more has none of its own
        assert notes("21")
        mute = lambda until: settings(None, channel_overrides=[{"channel_id": "5", "muted": True, "message_notifications": 3, "mute_config": {"end_time": until}}])
        mute("2020-01-01T00:00:00.000000+00:00")
        assert notes("5")
        mute("2999-01-01T00:00:00.000000+00:00")
        assert not notes("5")
        mute(None)
        assert not notes("5")
        settings(None)
        event("SESSIONS_REPLACE", [{"session_id": "a", "status": "dnd"}])
        assert not notes("5") and not notes("21", **me)
        event("SESSIONS_REPLACE", [{"session_id": "a", "status": "online"}])
        assert notes("5")
        # waiting costs nothing, and stopping is still quick
        ticks = lambda: sum(int(open(f"/proc/{p.pid}/task/{t}/status").read().split("voluntary_ctxt_switches:")[1].split()[0]) for t in os.listdir(f"/proc/{p.pid}/task"))
        time.sleep(0.5)
        before = ticks()
        time.sleep(3)
        waits = ticks() - before
        ask(cmd="quit")
        assert p.wait(10) == 0
        log.seek(0)
        text = log.read()
        assert "Sanitizer" not in text and "runtime error" not in text, text[-4000:]
        print(f"uc-discord: ok ({waits} wakeups in 3 s of nothing)")
        assert waits <= 6 or not idle, waits


if __name__ == "__main__":
    server = Server(("127.0.0.1", int(sys.argv[1])), Discord)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    check(sys.argv[2], False)
    check(sys.argv[3], True)
