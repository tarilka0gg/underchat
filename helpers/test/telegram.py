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
    # answers say which command they are for, as the hub's ids tell them apart
    said = lambda mid, text: {**message({"@type": "messageText", "text": {"text": text}}), "id": mid, "is_outgoing": True}
    got = run(helper, [chat(5),
        {"@type": "messages", "@extra": "hist:5:1:0\x1f3:cli1", "messages": [said(9, "a")]},
        {"@type": "foundChatMessages", "@extra": "srch:5:5:0\nq: \"ж\n\x1f3:cli2", "messages": [said(8, "b")], "next_from_message_id": 0},
        {"@type": "foundMessages", "@extra": "srch:1:0:0\nq\x1f3:cli3", "messages": [said(7, "c"), said(6, "over the limit")], "next_offset": "more"},
        {"@type": "ok", "@extra": "td\x1f3:td1"}, {"@type": "error", "@extra": "td\x1f3:td2", "message": "CHAT_ADMIN_REQUIRED"},
        {**said(103, "g"), "@extra": "td\x1f3:td3", "sending_state": {"@type": "messageSendingStatePending"}},
        {"@type": "updateMessageSendSucceeded", "old_message_id": 103, "message": said(203, "g")},
        {"@type": "updateNewCallbackQuery", "id": "77", "chat_id": 5},
        {"@type": "error", "@extra": "hist:6:1:0\x1f3:cli4", "message": "Chat not found"},
        {**said(100, "d"), "@extra": "send\x1f3:cli5"}, {**said(101, "e"), "@extra": "send\x1f3:cli6"}, {**said(102, "f"), "@extra": "send"},
        {"@type": "updateMessageSendSucceeded", "old_message_id": 100, "message": said(200, "d")},
        {"@type": "updateMessageSendFailed", "old_message_id": 101, "message": said(101, "e"), "error": {"message": "NO"}},
        {"@type": "updateMessageSendSucceeded", "old_message_id": 102, "message": said(202, "f")}],
        [{"cmd": "search", "chat": "5", "query": 'say "ж"\n', "limit": 3, "id": "3:cli7"}, {"cmd": "search", "query": "x"}, {"cmd": "search", "chat": "x", "query": "x", "id": "3:cli8"},
         {"cmd": "history", "chat": "5", "id": "3:cli9"}, {"cmd": "send", "chat": "5", "text": "hi", "id": "3:cli10"},
         {"cmd": "td", "id": "3:td4", "request": {"@type": "getChat", "chat_id": 5, "@extra": "mine"}}, {"cmd": "td", "id": "3:td5"}])
    assert [e["update"]["id"] for e in got if e["ev"] == "bot_update"] == ["77"]
    # a chat left or deleted leaves the list
    gone = run(helper, [chat(6), {"@type": "updateChatLastMessage", "chat_id": 6, "positions": []}], [])
    assert [e["order"] for e in gone if e["ev"] == "chat" and e["id"] == "6"][-1:] == [0], gone
    assert [e.get("gone") for e in gone if e["ev"] == "chat" and e["id"] == "6"][-1], gone
    td = sorted((e["for"], e["ev"]) for e in got if e.get("for", "").startswith("3:td"))
    assert td == [("3:td1", "td"), ("3:td2", "error"), ("3:td3", "sent"), ("3:td5", "error")], td
    answers = sorted((e["for"], e["ev"], e.get("id") or e.get("message") or e.get("text")) for e in got if e.get("for", "").startswith("3:cli"))
    assert answers == [("3:cli1", "history_done", None), ("3:cli1", "message", "9"), ("3:cli2", "message", "8"), ("3:cli2", "search_done", None),
                       ("3:cli3", "message", "7"), ("3:cli3", "search_done", None), ("3:cli4", "error", "Chat not found"), ("3:cli5", "sent", "200"),
                       ("3:cli6", "error", "message not sent: NO"), ("3:cli8", "error", "search: no chat x")], answers
    # find: every part's answer, then one find_done
    user = lambda i, name, **more: {"@type": "updateUser", "user": {"id": i, "first_name": name, "type": {"@type": "userTypeRegular"}, **more}}
    place = {"@type": "updateNewChat", "chat": {"id": -100, "title": "News", "type": {"@type": "chatTypeSupergroup", "supergroup_id": 10, "is_channel": True}, "positions": []}}
    parts = lambda i: [{"@type": "users", "user_ids": [7]}, {"@type": "chats", "chat_ids": [-100]}, {"@type": "error", "message": "nobody"}, {"@type": "chats", "chat_ids": [8, 99]},
                       {"@type": "foundMessages", "messages": [said(3, "hey")]}, {"@type": "foundMessages", "messages": []}, {"@type": "foundMessages", "messages": []}]
    names = ["contacts", "chats", "name", "public", "messages", "files", "files2"]
    # (the stand-in answers whenever it likes: before the question, nothing ends twice)
    got = run(helper, [user(7, "Ann", phone_number="380445550123"), user(8, "Helper", type={"@type": "userTypeBot"}), chat(8), chat(5),
                       {"@type": "updateSupergroup", "supergroup": {"id": 10, "member_count": 5, "usernames": {"active_usernames": ["news"]}}}, place]
              + [{**p, "@extra": f"find:{n}\x1f3:find1"} for n, p in zip(names, parts(0))],
              [{"cmd": "find", "query": "0445", "id": "3:find2"}, {"cmd": "find", "query": "x", "more": True, "id": "3:find3"}, {"cmd": "find", "query": "no id"},
               {"cmd": "history", "chat": "5", "around": "9", "id": "3:near"}, {"cmd": "history", "chat": "5", "after": "9", "id": "3:near"}])
    found = [(e["kind"], e["chat"], e["title"], e["sub"]) for e in got if e["ev"] == "found" and e["for"] == "3:find1"]
    assert found == [("person", "7", "Ann", "+380445550123"), ("channel", "-100", "News", "@news · 5 members"), ("bot", "8", "Helper", "")], found
    assert [(e["in"], e["chat_title"]) for e in got if e["ev"] == "message"] == [("messages", "C5")], got
    assert [e["for"] for e in got if e["ev"] == "find_done"] == ["3:find3"], got
    # which new messages notify: the chat's own settings, else its kind's
    forever = 2**31 - 1
    own = lambda **s: {"use_default_mute_for": "mute_for" not in s, "use_default_show_preview": "show_preview" not in s, "use_default_disable_mention_notifications": "disable_mention_notifications" not in s, **s}
    place = [{"list": {"@type": "chatListMain"}, "order": "7"}]
    group = lambda i, listed=True, channel=False, **s: {"@type": "updateNewChat", "chat": {"id": i, "title": f"G{i}", "type": {"@type": "chatTypeSupergroup", "supergroup_id": -i, "is_channel": channel}, "positions": place if listed else [], "notification_settings": own(**s)}}
    scope = lambda name, mute, preview=True: {"@type": "updateScopeNotificationSettings", "scope": {"@type": f"notificationSettingsScope{name}Chats"}, "notification_settings": {"mute_for": mute, "show_preview": preview}}
    come = lambda i, **more: {"@type": "updateNewMessage", "message": {**message({"@type": "messageText", "text": {"text": "x"}}), "chat_id": i, "id": 1000 - i, **more}}
    got = run(helper, [scope("Private", 0, False), scope("Group", forever), scope("Channel", 0), chat(5), chat(6), group(-1), group(-2, mute_for=0), group(-3, mute_for=forever, disable_mention_notifications=True),
        group(-4, channel=True), group(-5, listed=False, channel=True), {"@type": "updateChatNotificationSettings", "chat_id": 6, "notification_settings": own(mute_for=3600)},
        come(5), come(5, is_outgoing=True, id=1), come(6), come(-1), come(-1, contains_unread_mention=True, id=2), come(-2), come(-3, contains_unread_mention=True), come(-4), come(-5),
        {**message({"@type": "messageText", "text": {"text": "x"}}), "@extra": "refetch"}], [])
    told = [(e["chat"], e.get("notify")) for e in got if e["ev"] == "message"]
    assert told[:9] == [("5", "name"), ("5", None), ("6", None), ("-1", None), ("-1", "text"), ("-2", "text"), ("-3", None), ("-4", "text"), ("-5", None)], told
    assert all(n is None for _, n in told[9:]), told
    # commands while the people and chats they look up still arrive
    people = [{"@type": "updateUser", "user": {"id": 100 + i, "first_name": f"User {i}"}} for i in range(3000)]
    both = [u for i, p in enumerate(people) for u in (p, chat(100 + i))]
    ask = [{"cmd": c, "chat": str(100 + i)} for i in range(0, 3000, 5) for c in ("info", "commands", "members")]
    run(threads or helper, both, ask)
    print("uc-telegram: ok")


if __name__ == "__main__":
    main(*sys.argv[1:])
