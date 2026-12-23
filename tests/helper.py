#!/usr/bin/env python3
"""Stands in for every network's helper in tests/cli.rs: made-up chats, the
protocol of docs/PROTOCOL.md on stdin and stdout, and no network."""
import json
import sys
import time

folder = sys.argv[1]
with open(folder + "/starts", "a") as f:
    f.write("start\n")
FIRST = 1766200000


def say(ev, **more):
    print(json.dumps({"ev": ev, **more}), flush=True)


def message(i):
    m = {"chat": "5", "id": str(i), "from": "Me" if i % 5 == 0 else "Ann", "mine": i % 5 == 0, "text": f"number {i}", "time": FIRST + i * 60}
    if i == 248:
        m.update(text="look here", media={"kind": "photo", "file": "f248", "w": 4, "h": 3})
    if i == 249:
        m.update(text="", media={"kind": "voice", "file": "", "w": 0, "h": 0, "play": {"file": "f249", "duration": 3, "size": 9}})
    return m


# who is what in the group -100
STATUS = {10: {"@type": "chatMemberStatusCreator"}, 11: {"@type": "chatMemberStatusAdministrator"}, 12: {"@type": "chatMemberStatusMember"},
          13: {"@type": "chatMemberStatusBanned", "banned_until_date": 0}, 14: {"@type": "chatMemberStatusRestricted", "is_member": True, "permissions": {}}}
PEOPLE = {10: "Olena", 11: "Ivan", 12: "Spammer", 13: "Gone", 14: "Quiet"}


def td(q):
    """What TDLib would say (a str: its error)."""
    t = q["@type"]
    if t == "getUser":
        return {"@type": "user", "id": q["user_id"], "first_name": PEOPLE[q["user_id"]], "last_name": "", "phone_number": "380445550123", "type": {"@type": "userTypeRegular"}}
    if t == "getChat":
        if q["chat_id"] not in (-100, 5):
            return "Chat not found"
        return {"@type": "chat", "id": q["chat_id"], "title": "x", "type": {"@type": "chatTypeSupergroup", "supergroup_id": 100}, "permissions": {"can_send_basic_messages": True, "can_send_photos": True}}
    if t == "getChatMember":
        return {"@type": "chatMember", "status": STATUS[q["member_id"]["user_id"]]}
    if t == "getSupergroupMembers":
        l = [{"member_id": {"@type": "messageSenderUser", "user_id": i}, "status": s} for i, s in STATUS.items()]
        return {"@type": "chatMembers", "total_count": 5, "members": l[q["offset"]:][:q["limit"]]}
    if t == "searchChatMembers":
        return {"@type": "chatMembers", "members": [{"member_id": {"user_id": i}} for i, n in PEOPLE.items() if q["query"].lower() in n.lower()]}
    if t == "parseMarkdown":
        return q["text"]
    if t == "getMessage":
        poll = {"question": {"text": "Lunch?"}, "options": [{"text": {"text": w}, "voter_count": n, "vote_percentage": 50, "is_chosen": n == 2} for w, n in (("Pizza", 2), ("Soup", 2))],
                "total_voter_count": 4, "can_get_voters": True, "type": {"@type": "pollTypeRegular"}}
        rows = [[{"text": "Yes", "type": {"@type": "inlineKeyboardButtonTypeCallback", "data": "eWVz"}}, {"text": "Pay", "type": {"@type": "inlineKeyboardButtonTypeBuy"}}]]
        return {"@type": "message", "sender_id": {"@type": "messageSenderUser", "user_id": 12}, "content": {"@type": "messagePoll", "poll": poll}, "reply_markup": {"rows": rows}}
    if t == "getPollVoters":
        return {"@type": "pollVoters", "voters": [{"voter_id": {"user_id": i}} for i in (11, 12)[q["offset"]:]]}
    if t == "getCallbackQueryAnswer":
        return {"@type": "callbackQueryAnswer", "text": "Thanks! Your code: 12345"}
    if t == "sendMessage":
        return {"@type": "sent"}
    return {"@type": "ok"}


for line in sys.stdin:
    c = json.loads(line)
    cmd = c["cmd"]
    # every answer to a command with an id says which one
    to = {"for": c["id"]} if "id" in c else {}
    if cmd == "start":
        if folder.endswith("/out"):
            say("auth", state="need_login", methods=["qr"])
            continue
        say("auth", state="ready", name="Me", id="1")
        say("chat", id="-100", title="Робота", order=7, unread=0, last={"id": "1", "text": "hi", "time": FIRST - 60 * 6 - 40})
        say("chat", id="5", title="Ann", order=5)
        say("chat", id="77", title="An old one", order=0)
        say("chat", id="88", title="Left it", order=8)
        say("chat", id="88", title="Left it", order=0, gone=True)
        say("chat", id="5", order=9, unread=2, last={"id": "9", "text": "line one\nline two", "time": FIRST - 60 * 5 - 40})
        say("file", file="f248", path="/pics/248.jpg")
    elif cmd == "history":
        if c["chat"] == "404":
            say("error", text="Chat not found", **to)
            continue
        end = int(c.get("before", 251))
        if c["chat"] == "5":
            for i in range(end - 1, max(0, end - 1 - c["limit"]), -1):
                say("message", **message(i), **to)
        say("history_done", chat=c["chat"], **to)
    elif cmd == "search":
        assert "discord" not in folder, "Discord's helper has no search"
        found = [m for m in map(message, range(250, 0, -1)) if c["query"].lower() in m["text"]]
        for m in found[: c["limit"]]:
            say("message", **m, **to)
        say("search_done", **to, **({"note": "only what is here"} if "whatsapp" in folder else {}))
    elif cmd == "send":
        if c["text"].startswith("refuse"):
            say("error", text="message not sent: CHAT_WRITE_FORBIDDEN", **to)
            continue
        if c["text"].startswith("poke"):
            # someone writes back, in two chats
            for i, chat in enumerate(("5", "-100")):
                n = int(c["text"][5:]) + i
                say("message", chat=chat, id=str(n), text=f"poked {n}", mine=False, time=int(time.time()), notify="text", **{"from": "Ann"})
        m = {"chat": c["chat"], "from": "Me", "mine": True, "text": c["text"], "time": FIRST}
        say("message", id="tmp", status="sending", **m)
        say("message", id="1001", replaces="tmp", status="sent", **m)
        say("sent", chat=c["chat"], message="1001", **to)
    elif cmd == "td":
        q = c["request"]
        with open(folder + "/td", "a") as f:
            f.write(json.dumps(q) + "\n")
        answer = td(q)
        if isinstance(answer, str):
            say("error", text=answer, **to)
        elif answer["@type"] == "sent":
            say("message", id="1048576000", chat=str(q["chat_id"]), mine=True, text="", time=FIRST, **{"from": "Me"})
            say("sent", chat=str(q["chat_id"]), message="1048576000", **to)
        else:
            say("td", result=answer, **to)
    elif cmd == "quit":
        break
