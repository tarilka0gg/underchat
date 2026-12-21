#!/usr/bin/env python3
"""uc-telegram on a stand-in for TDLib (tdstub.c): run by `make check`.
usage: telegram.py <uc-telegram built with the stub> [<the same with -fsanitize=thread>]"""
import json
import os
import subprocess
import sys
import tempfile


def run(binary, updates, commands):
    ready = [
        {"@type": "updateAuthorizationState", "authorization_state": {"@type": "authorizationStateReady"}},
        {"@type": "user", "@extra": "me", "id": 1, "first_name": "Me"},
    ]
    with tempfile.TemporaryDirectory() as d:
        with open(d + "/td", "w") as f:
            f.writelines(json.dumps(u, ensure_ascii=False) + "\n" for u in ready + updates)
        env = {"PATH": "/usr/bin:/bin", "HOME": d, "TDSTUB": d + "/td", "TG_APIID": "1", "TG_APIHASH": "x"}
        env["ASAN_OPTIONS"] = "hard_rss_limit_mb=4000:detect_leaks=0"
        env["TSAN_OPTIONS"] = "hard_rss_limit_mb=4000"
        lines = [{"cmd": "start"}, *commands]
        text = "".join(json.dumps(c) + "\n" for c in lines)
        # the end of the commands ends the helper, once it read every update
        p = subprocess.run([binary, d], input=text.encode(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=120)
    log = p.stderr.decode(errors="replace")
    assert p.returncode == 0 and "Sanitizer" not in log and "runtime error" not in log, log[-4000:]
    return [json.loads(line) for line in p.stdout.decode().splitlines()]


def chat(cid):
    place = {"list": {"@type": "chatListMain"}, "order": str(5000 + cid)}
    kind = {"@type": "chatTypePrivate", "user_id": cid}
    return {"@type": "updateNewChat", "chat": {"id": cid, "title": f"C{cid}", "type": kind, "positions": [place]}}


def message(content):
    sender = {"@type": "messageSenderUser", "user_id": 7}
    return {"@type": "message", "id": 9, "chat_id": 5, "date": 1766200000, "sender_id": sender, "content": content}


def new(content):
    return {"@type": "updateNewMessage", "message": message(content)}


def table(rows):
    cells = [[{"text": {"@type": "richTextPlain", "text": c}} for c in r] for r in rows]
    return {"@type": "messageRichMessage", "message": {"blocks": [{"@type": "pageBlockTable", "cells": cells}]}}


def main(helper, threads=None):
    # a post longer than the chat list keeps, cut at any byte of its letters
    for lead in ("", "a"):
        text = {"@type": "messageText", "text": {"text": lead + "ж" * 9000}}
        got = run(helper, [chat(5), {"@type": "updateChatLastMessage", "chat_id": 5, "last_message": message(text), "positions": []}, new(text)], [])
        last = [e["last"]["text"] for e in got if e["ev"] == "chat" and "last" in e]
        assert len(last) == 1 and last[0] == (lead + "ж" * 9000)[: len(last[0])] and len(last[0]) > 2000, last
        full = [e["text"] for e in got if e["ev"] == "message"]
        assert len(full) == 1 and full[0] == (lead + "ж" * 9000)[: len(full[0])], full
    # cells longer than a table keeps
    for lead in range(4):
        for letter in "ж中😀":
            for rows in ([["x" * lead + letter * 3000]], [["x" * lead + (letter * 20 + " ") * 200, "b"]]):
                assert [e["ev"] for e in run(helper, [chat(5), new(table(rows))], [])].count("message") == 1
    # a vote for everything in a long poll
    run(helper, [chat(5)], [{"cmd": "vote", "chat": "5", "message": "9", "options": [str(10**12 + i) for i in range(100)]}])
    # commands while the people and chats they look up still arrive
    people = [{"@type": "updateUser", "user": {"id": 100 + i, "first_name": f"User {i}"}} for i in range(3000)]
    both = [u for i, p in enumerate(people) for u in (p, chat(100 + i))]
    ask = [{"cmd": c, "chat": str(100 + i)} for i in range(0, 3000, 5) for c in ("info", "commands", "members")]
    run(threads or helper, both, ask)
    print("uc-telegram: ok")


if __name__ == "__main__":
    main(*sys.argv[1:])
